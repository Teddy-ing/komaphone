//! Dyadic `2:1` GPU zoom-out mip pyramid planner (`TRL-09-A`).
//!
//! Strictly operates on exact `2:1` dyadic transitions (`TileKey::dyadic_children() == Some(...)`),
//! skipping cross-depth `1.5625×` boundaries. Distinguishes authoritative `CompleteMip`
//! (`mip_depth <= 3`), non-authoritative `PartialMip` (queues CPU static backfill), surgical
//! untouched-sibling preservation, `O(depth)` upward propagation across resident ancestors, and
//! a hard per-frame cap (`MAX_MIP_SYNTH_PER_FRAME = 32`).

use std::collections::BTreeSet;

use photocraft_engine::scene::spatial::{MAX_TILE_LOD, TileKey};

use super::atlas::{LayerTileSlotKey, PerLayerTileAtlas, SlotOrigin};
use super::compositor_shader::{MipDyadicDispatch, MipQuadrantInput};

/// Maximum chained GPU mip depth considered authoritative without queuing CPU static backfill.
pub(crate) const MAX_AUTHORITATIVE_MIP_DEPTH: u8 = 3;

/// Maximum GPU mip synthesis jobs scheduled in a single frame.
pub(crate) const MAX_MIP_SYNTH_PER_FRAME: usize = 32;

/// Planned source for one quadrant (`c00`, `c10`, `c01`, `c11`) of a parent tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MipQuadrantSource {
    Empty,
    ChildSlot(u32),
    KeepSeed,
}

/// Complete specification of one GPU dyadic mip synthesis job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MipSynthJob {
    pub layer_id: u8,
    pub parent: TileKey,
    pub target_seq: u64,
    pub quadrants: [MipQuadrantSource; 4],
    pub seed_slot: Option<u32>,
    pub result_origin: SlotOrigin,
    /// `true` iff all 4 quadrants are covered (`CompleteMip`) and `mip_depth <= MAX_AUTHORITATIVE_MIP_DEPTH`.
    pub authoritative: bool,
    /// `true` whenever CPU static backfill should still be scheduled for `(layer_id, parent)`.
    pub needs_cpu_backfill: bool,
}

/// Planning decision for a candidate coarse parent tile `(layer_id, parent)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MipPlanOutcome {
    /// `parent.dyadic_children()` is `None` (LOD 0 or cross-depth `1.5625×` boundary).
    NotDyadic,
    /// All 4 dyadic children are known empty at `required_seq`; caller marks parent empty with 0 GPU work.
    AllEmpty,
    /// No fresh resident or empty child coverage exists; caller fetches CPU static tile.
    NoCoverage,
    /// GPU dyadic mip synthesis job is ready to execute.
    Synthesize(MipSynthJob),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildState {
    Empty,
    Resident { slot: u32, mip_depth: u8 },
    UntouchedSeed,
    Missing,
}

/// Whether an atlas slot satisfies a visible tile without needing CPU static backfill.
#[inline]
pub(crate) const fn is_gpu_satisfied(origin: SlotOrigin, pending_assets: usize) -> bool {
    if pending_assets > 0 {
        return false;
    }
    match origin {
        SlotOrigin::CpuStatic | SlotOrigin::GpuStatic => true,
        SlotOrigin::CompleteMip { mip_depth } => mip_depth <= MAX_AUTHORITATIVE_MIP_DEPTH,
        SlotOrigin::PartialMip { .. } | SlotOrigin::Dynamic | SlotOrigin::PostCommitHandoff => false,
    }
}

/// Return the effective mip depth of a clean child slot (`0` for `CpuStatic` / `GpuStatic`, `d`
/// for `CompleteMip`). `PartialMip`, `Dynamic`, and `PostCommitHandoff` slots are never promoted
/// as clean mip inputs.
#[inline]
pub(crate) const fn child_mip_depth(origin: SlotOrigin) -> Option<u8> {
    match origin {
        SlotOrigin::CpuStatic | SlotOrigin::GpuStatic => Some(0),
        SlotOrigin::CompleteMip { mip_depth } => Some(mip_depth),
        SlotOrigin::PartialMip { .. } | SlotOrigin::Dynamic | SlotOrigin::PostCommitHandoff => None,
    }
}

/// Plan GPU dyadic mip synthesis for `(layer_id, parent)` against the current `atlas`.
///
/// `is_tile_valid_at_seq(layer_id, tile, seq)` returns `true` when `tile` on `layer_id` has had
/// zero edits after `seq` (i.e. pixels rendered at `seq` remain exact at `required_seq`).
/// This enables reusing unmodified resident children, surgical untouched-sibling promotion from an
/// already-resident parent `seed_slot`, and treating untouched children of a previously-empty
/// parent (`atlas.empty_seq(layer_id, parent)` at `scope_gen`) as known `Empty`.
pub(crate) fn plan_parent_mip<F>(
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    parent: TileKey,
    scope_gen: u64,
    required_seq: u64,
    is_tile_valid_at_seq: F,
) -> MipPlanOutcome
where
    F: Fn(u8, TileKey, u64) -> bool,
{
    let Some(children) = parent.dyadic_children() else {
        return MipPlanOutcome::NotDyadic;
    };

    // Inspect an existing static slot for `parent` to see if it can seed untouched quadrants.
    let mut seed_slot: Option<u32> = None;
    let mut seed_seq: u64 = 0;
    let mut seed_valid_mask: u8 = 0;
    let mut seed_depth: u8 = 0;
    if let Some((slot, meta)) = atlas.peek_slot(LayerTileSlotKey { layer_id, tile: parent, dynamic: false })
        && meta.scope_gen == scope_gen
        && meta.pending_assets == 0
    {
        match meta.origin {
            SlotOrigin::CpuStatic | SlotOrigin::GpuStatic => {
                seed_slot = Some(slot);
                seed_seq = meta.validated_seq;
                seed_valid_mask = 0b1111;
                seed_depth = 0;
            }
            SlotOrigin::CompleteMip { mip_depth } => {
                seed_slot = Some(slot);
                seed_seq = meta.validated_seq;
                seed_valid_mask = 0b1111;
                seed_depth = mip_depth;
            }
            SlotOrigin::PartialMip { valid_mask, mip_depth } if valid_mask != 0 => {
                seed_slot = Some(slot);
                seed_seq = meta.validated_seq;
                seed_valid_mask = valid_mask;
                seed_depth = mip_depth;
            }
            SlotOrigin::PartialMip { .. } | SlotOrigin::Dynamic | SlotOrigin::PostCommitHandoff => {}
        }
    }

    let parent_empty_seq = if seed_slot.is_none() && atlas.scope_gen() == scope_gen { atlas.empty_seq(layer_id, parent) } else { None };

    let mut states = [ChildState::Missing; 4];
    let mut fresh_count = 0u8;
    let mut resident_count = 0u8;
    let mut empty_count = 0u8;
    let mut untouched_count = 0u8;
    let mut missing_count = 0u8;

    for (q, &child) in children.iter().enumerate() {
        let q_bit = 1u8 << q;
        let state = if let Some((slot, meta)) = atlas.peek_slot(LayerTileSlotKey { layer_id, tile: child, dynamic: false })
            && meta.scope_gen == scope_gen
            && meta.pending_assets == 0
            && let Some(mip_depth) = child_mip_depth(meta.origin)
            && (meta.validated_seq >= required_seq || is_tile_valid_at_seq(layer_id, child, meta.validated_seq))
        {
            ChildState::Resident { slot, mip_depth }
        } else if atlas.scope_gen() == scope_gen
            && let Some(eseq) = atlas.empty_seq(layer_id, child)
            && (eseq >= required_seq || is_tile_valid_at_seq(layer_id, child, eseq))
        {
            ChildState::Empty
        } else if seed_slot.is_some() && (seed_valid_mask & q_bit) != 0 && is_tile_valid_at_seq(layer_id, child, seed_seq) {
            ChildState::UntouchedSeed
        } else if let Some(peseq) = parent_empty_seq
            && is_tile_valid_at_seq(layer_id, child, peseq)
        {
            ChildState::Empty
        } else {
            ChildState::Missing
        };

        match state {
            ChildState::Resident { .. } => {
                fresh_count += 1;
                resident_count += 1;
            }
            ChildState::Empty => {
                fresh_count += 1;
                empty_count += 1;
            }
            ChildState::UntouchedSeed => {
                untouched_count += 1;
            }
            ChildState::Missing => {
                missing_count += 1;
            }
        }
        states[q] = state;
    }

    if fresh_count == 0 {
        return MipPlanOutcome::NoCoverage;
    }
    if empty_count == 4 {
        return MipPlanOutcome::AllEmpty;
    }

    let mut quadrants = [MipQuadrantSource::Empty; 4];
    let mut valid_mask = 0u8;
    let mut max_child_depth = 0u8;
    let mut uses_seed = false;

    for (q, &state) in states.iter().enumerate() {
        let q_bit = 1u8 << q;
        match state {
            ChildState::Resident { slot, mip_depth } => {
                quadrants[q] = MipQuadrantSource::ChildSlot(slot);
                valid_mask |= q_bit;
                max_child_depth = max_child_depth.max(mip_depth);
            }
            ChildState::Empty => {
                quadrants[q] = MipQuadrantSource::Empty;
                valid_mask |= q_bit;
            }
            ChildState::UntouchedSeed => {
                quadrants[q] = MipQuadrantSource::KeepSeed;
                valid_mask |= q_bit;
                uses_seed = true;
            }
            ChildState::Missing => {
                if seed_slot.is_some() {
                    quadrants[q] = MipQuadrantSource::KeepSeed;
                    uses_seed = true;
                } else {
                    quadrants[q] = MipQuadrantSource::Empty;
                }
            }
        }
    }

    if resident_count == 0 && !uses_seed {
        return MipPlanOutcome::NoCoverage;
    }

    let mut result_depth = if resident_count > 0 {
        max_child_depth.saturating_add(1)
    } else if untouched_count > 0 {
        seed_depth.max(1)
    } else {
        1
    };
    if uses_seed {
        result_depth = result_depth.max(seed_depth);
    }

    let (result_origin, authoritative) = if missing_count == 0 && valid_mask == 0b1111 {
        let auth = result_depth <= MAX_AUTHORITATIVE_MIP_DEPTH;
        (SlotOrigin::CompleteMip { mip_depth: result_depth }, auth)
    } else {
        (SlotOrigin::PartialMip { valid_mask, mip_depth: result_depth }, false)
    };

    MipPlanOutcome::Synthesize(MipSynthJob {
        layer_id,
        parent,
        target_seq: required_seq,
        quadrants,
        seed_slot: if uses_seed { seed_slot } else { None },
        result_origin,
        authoritative,
        needs_cpu_backfill: !authoritative,
    })
}

/// Whether a non-resident intermediate dyadic ancestor `parent` (above `known_child`) has enough
/// provenance in `atlas` at `scope_gen` to bridge upward propagation cleanly without allocating an
/// unseeded `PartialMip` across never-visited levels:
/// - `parent` itself was previously recorded empty (`atlas.empty_seq`), OR
/// - all three sibling children of `known_child` under `parent` are already clean resident slots
///   or recorded empty in `atlas` at `scope_gen`.
fn can_bridge_intermediate(atlas: &PerLayerTileAtlas, layer_id: u8, parent: TileKey, known_child: TileKey, scope_gen: u64) -> bool {
    if atlas.scope_gen() == scope_gen && atlas.empty_seq(layer_id, parent).is_some() {
        return true;
    }
    let Some(children) = parent.dyadic_children() else {
        return false;
    };
    children.into_iter().all(|child| {
        if child == known_child {
            return true;
        }
        if let Some((_, meta)) = atlas.peek_slot(LayerTileSlotKey { layer_id, tile: child, dynamic: false })
            && meta.scope_gen == scope_gen
            && meta.pending_assets == 0
            && child_mip_depth(meta.origin).is_some()
        {
            return true;
        }
        atlas.scope_gen() == scope_gen && atlas.empty_seq(layer_id, child).is_some()
    })
}

/// Collect dyadic ancestor tiles that should be updated after `changed_tiles` were uploaded or
/// edited, walking `O(depth)` upward via `dyadic_parent()` and stopping at cross-depth `1.5625×`
/// boundaries or unbridgeable never-visited gaps.
///
/// For each changed tile, walks up through resident ancestors (and bridgeable previously-empty or
/// fully-covered non-resident intermediates), finds the coarsest resident ancestor at `scope_gen`
/// that actually needs updating (`!is_gpu_satisfied` or `validated_seq < start_seq`), and emits
/// every ancestor `0..=top_resident`. That lets newly drawn or erased strokes propagate cleanly
/// through previously-empty intermediate levels without wasting mip budget on already-valid
/// ancestors during unedited zoom-ins or allocating unseeded `PartialMip` slots across distant
/// unvisited gaps.
///
/// Returned targets are deduplicated, sorted in ascending `lod` order (so level `L+1` feeds
/// `L+2`), and strictly capped to `max_jobs.min(MAX_MIP_SYNTH_PER_FRAME)`.
pub(crate) fn collect_upward_propagation_targets(
    atlas: &PerLayerTileAtlas,
    changed_tiles: &[(u8, TileKey)],
    scope_gen: u64,
    max_jobs: usize,
) -> Vec<(u8, TileKey)> {
    let cap = max_jobs.min(MAX_MIP_SYNTH_PER_FRAME);
    if cap == 0 || changed_tiles.is_empty() {
        return Vec::new();
    }
    // Keyed by `(lod, layer_id, tx, ty)` so iteration order is strictly ascending `lod`.
    let mut visited: BTreeSet<(u8, u8, i128, i128)> = BTreeSet::new();
    let mut chain: Vec<TileKey> = Vec::with_capacity(10);
    for &(layer_id, start_tile) in changed_tiles {
        chain.clear();
        let start_seq = atlas
            .peek_slot(LayerTileSlotKey { layer_id, tile: start_tile, dynamic: false })
            .filter(|(_, meta)| meta.scope_gen == scope_gen)
            .map(|(_, meta)| meta.validated_seq)
            .or_else(|| (atlas.scope_gen() == scope_gen).then(|| atlas.empty_seq(layer_id, start_tile)).flatten());
        let mut cursor = start_tile;
        let mut top_resident: Option<usize> = None;
        while chain.len() < usize::from(MAX_TILE_LOD)
            && let Some(parent) = cursor.dyadic_parent()
        {
            let key = LayerTileSlotKey { layer_id, tile: parent, dynamic: false };
            if let Some((_, meta)) = atlas.peek_slot(key)
                && meta.scope_gen == scope_gen
            {
                let idx = chain.len();
                chain.push(parent);
                let needs_update = !is_gpu_satisfied(meta.origin, meta.pending_assets) || start_seq.is_none_or(|seq| meta.validated_seq < seq);
                if needs_update {
                    top_resident = Some(idx);
                }
            } else if can_bridge_intermediate(atlas, layer_id, parent, cursor, scope_gen) {
                chain.push(parent);
            } else {
                break;
            }
            cursor = parent;
        }
        if let Some(top) = top_resident
            && let Some(ancestors) = chain.get(..=top)
        {
            for &parent in ancestors {
                visited.insert((parent.lod, layer_id, parent.tx, parent.ty));
            }
        }
    }
    visited.into_iter().take(cap).map(|(lod, layer_id, tx, ty)| (layer_id, TileKey { lod, tx, ty })).collect()
}

/// Convert a planned [`MipSynthJob`] and allocated destination slot into a GPU [`MipDyadicDispatch`].
pub(crate) fn job_to_dispatch(atlas: &PerLayerTileAtlas, job: &MipSynthJob, dst_slot: u32) -> MipDyadicDispatch {
    let quadrants = job.quadrants.map(|q| match q {
        MipQuadrantSource::Empty => MipQuadrantInput::Empty,
        MipQuadrantSource::ChildSlot(slot) => MipQuadrantInput::Child(atlas.slot_address(slot)),
        MipQuadrantSource::KeepSeed => MipQuadrantInput::KeepSeed,
    });
    MipDyadicDispatch { lod: job.parent.lod, quadrants, seed: job.seed_slot.map(|s| atlas.slot_address(s)), dst: atlas.slot_address(dst_slot) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::komaphone_world_gpu::atlas::{AllocOutcome, AtlasConfig, LayerSlotKind, SlotAllocRequest};

    fn alloc_static(atlas: &mut PerLayerTileAtlas, layer_id: u8, tile: TileKey, origin: SlotOrigin, seq: u64) -> u32 {
        let AllocOutcome::Ready(slot) = atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id, tile, dynamic: false },
                kind: LayerSlotKind::Static,
                origin,
                validated_seq: seq,
                scope_gen: 1,
                frame: seq.max(1),
                hidden_layers_mask: 0,
            },
            true,
        ) else {
            panic!("expected slot allocation");
        };
        slot
    }

    #[test]
    fn complete_mip_all_four_children_resident() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 10, tx: 3, ty: -4 };
        let children = parent.dyadic_children().expect("LOD 10 is dyadic");
        let slots: [u32; 4] = children.map(|c| alloc_static(&mut atlas, 2, c, SlotOrigin::CpuStatic, 5));

        let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 2, parent, 1, 5, |_, _, _| false) else {
            panic!("expected CompleteMip synthesis");
        };
        assert_eq!(job.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(job.authoritative);
        assert!(!job.needs_cpu_backfill);
        assert_eq!(job.seed_slot, None);
        assert_eq!(job.quadrants, slots.map(MipQuadrantSource::ChildSlot));
        assert!(is_gpu_satisfied(job.result_origin, 0));
        assert!(!is_gpu_satisfied(job.result_origin, 1));
    }

    #[test]
    fn complete_mip_with_known_empty_siblings_and_all_empty_shortcut() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 9, tx: 0, ty: 0 };
        let children = parent.dyadic_children().expect("LOD 9 is dyadic");

        // All 4 empty -> AllEmpty (0 GPU work).
        for c in children {
            atlas.mark_empty(1, c, 7);
        }
        assert_eq!(plan_parent_mip(&atlas, 1, parent, 1, 7, |_, _, _| false), MipPlanOutcome::AllEmpty);

        // 2 resident + 2 empty -> CompleteMip, authoritative.
        let s0 = alloc_static(&mut atlas, 1, children[0], SlotOrigin::CpuStatic, 8);
        let s3 = alloc_static(&mut atlas, 1, children[3], SlotOrigin::CpuStatic, 8);
        atlas.mark_empty(1, children[1], 8);
        atlas.mark_empty(1, children[2], 8);
        let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 1, parent, 1, 8, |_, _, _| false) else {
            panic!("expected CompleteMip with empty siblings");
        };
        assert_eq!(job.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(job.authoritative);
        assert_eq!(job.quadrants, [MipQuadrantSource::ChildSlot(s0), MipQuadrantSource::Empty, MipQuadrantSource::Empty, MipQuadrantSource::ChildSlot(s3)]);
    }

    #[test]
    fn partial_mip_with_missing_dirty_siblings_queues_backfill() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 8, tx: 1, ty: 1 };
        let children = parent.dyadic_children().expect("LOD 8 is dyadic");
        let s0 = alloc_static(&mut atlas, 0, children[0], SlotOrigin::CpuStatic, 10);
        atlas.mark_empty(0, children[2], 10);

        let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 0, parent, 1, 10, |_, _, _| false) else {
            panic!("expected PartialMip");
        };
        assert_eq!(job.result_origin, SlotOrigin::PartialMip { valid_mask: 0b0101, mip_depth: 1 });
        assert!(!job.authoritative);
        assert!(job.needs_cpu_backfill);
        assert!(!is_gpu_satisfied(job.result_origin, 0));
        assert_eq!(job.quadrants, [MipQuadrantSource::ChildSlot(s0), MipQuadrantSource::Empty, MipQuadrantSource::Empty, MipQuadrantSource::Empty]);
    }

    #[test]
    fn cross_depth_1_5625x_boundaries_are_strictly_skipped() {
        let atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let mut skipped = 0usize;
        for lod in 0..=MAX_TILE_LOD {
            let parent = TileKey { lod, tx: 0, ty: 0 };
            if parent.dyadic_children().is_none() {
                assert_eq!(plan_parent_mip(&atlas, 0, parent, 1, 1, |_, _, _| true), MipPlanOutcome::NotDyadic);
                skipped += 1;
            }
        }
        // LOD 0 plus the 12 cross-depth 1.5625x boundaries.
        assert!(skipped >= 13, "expected LOD 0 + 12 cross-depth boundaries, got {skipped}");
    }

    #[test]
    fn surgical_untouched_sibling_preservation_promotes_to_complete_mip() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 10, tx: 0, ty: 0 };
        let children = parent.dyadic_children().expect("LOD 10 is dyadic");

        // Parent was previously rendered cleanly at seq=5.
        let seed_slot = alloc_static(&mut atlas, 0, parent, SlotOrigin::CpuStatic, 5);
        // Only child[1] was edited at seq=9 and re-uploaded; children[0,2,3] were evicted from GPU
        // but remain untouched since seq=5.
        let edited_slot = alloc_static(&mut atlas, 0, children[1], SlotOrigin::CpuStatic, 9);

        let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 0, parent, 1, 9, |_layer, tile, seq| tile != children[1] && seq >= 5) else {
            panic!("expected surgical CompleteMip");
        };
        assert_eq!(job.seed_slot, Some(seed_slot));
        assert_eq!(job.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(job.authoritative);
        assert!(!job.needs_cpu_backfill);
        assert_eq!(
            job.quadrants,
            [MipQuadrantSource::KeepSeed, MipQuadrantSource::ChildSlot(edited_slot), MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]
        );
    }

    #[test]
    fn authoritative_depth_cap_is_three() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 10, tx: 2, ty: 2 };
        let children = parent.dyadic_children().expect("LOD 10 is dyadic");

        for (child_depth, expect_auth) in [(0u8, true), (1, true), (2, true), (3, false)] {
            let origin = if child_depth == 0 { SlotOrigin::CpuStatic } else { SlotOrigin::CompleteMip { mip_depth: child_depth } };
            for c in children {
                alloc_static(&mut atlas, 0, c, origin, 20);
            }
            let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 0, parent, 1, 20, |_, _, _| false) else {
                panic!("expected synth");
            };
            assert_eq!(job.result_origin, SlotOrigin::CompleteMip { mip_depth: child_depth + 1 });
            assert_eq!(job.authoritative, expect_auth, "child_depth={child_depth}");
            assert_eq!(job.needs_cpu_backfill, !expect_auth);
        }
    }

    #[test]
    fn upward_propagation_ascending_lod_boundary_stop_and_cap_32() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        // Pick a tile whose dyadic_parent chain spans multiple LODs and hits a 1.5625x boundary.
        let base = TileKey { lod: 7, tx: 0, ty: 0 };
        let mut chain = Vec::new();
        let mut cur = base;
        while let Some(p) = cur.dyadic_parent() {
            alloc_static(&mut atlas, 0, p, SlotOrigin::CpuStatic, 1);
            chain.push(p);
            cur = p;
        }
        assert!(chain.len() >= 2, "LOD 7 should have at least 2 dyadic ancestors before 1.5625x boundary");
        // Also allocate the tile just above the 1.5625x boundary — must NOT be included.
        let boundary_lod = cur.lod + 1;
        alloc_static(&mut atlas, 0, TileKey { lod: boundary_lod, tx: 0, ty: 0 }, SlotOrigin::CpuStatic, 1);

        let targets = collect_upward_propagation_targets(&atlas, &[(0, base)], 1, MAX_MIP_SYNTH_PER_FRAME);
        assert_eq!(targets.len(), chain.len());
        for w in targets.windows(2) {
            assert!(w[0].1.lod <= w[1].1.lod, "targets must be sorted in ascending LOD order");
        }
        assert!(targets.iter().all(|(_, t)| t.lod != boundary_lod), "must stop at 1.5625x boundary");

        // Verify MAX_MIP_SYNTH_PER_FRAME = 32 cap across many changed tiles.
        let mut changed = Vec::new();
        for x in 0..64i128 {
            let child = TileKey { lod: 7, tx: x * 2, ty: 0 };
            let parent = child.dyadic_parent().expect("dyadic");
            alloc_static(&mut atlas, 1, parent, SlotOrigin::CpuStatic, 1);
            changed.push((1u8, child));
        }
        let capped = collect_upward_propagation_targets(&atlas, &changed, 1, 100);
        assert_eq!(capped.len(), MAX_MIP_SYNTH_PER_FRAME);
        assert_eq!(MAX_MIP_SYNTH_PER_FRAME, 32);
    }

    #[test]
    fn empty_seq_respects_scope_gen_hic07() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 9, tx: 0, ty: 0 };
        let children = parent.dyadic_children().expect("LOD 9 is dyadic");
        for c in children {
            atlas.mark_empty(0, c, 10);
        }
        // Matching scope_gen=1 sees all 4 empty -> AllEmpty.
        assert_eq!(plan_parent_mip(&atlas, 0, parent, 1, 10, |_, _, _| true), MipPlanOutcome::AllEmpty);
        // Mismatched scope_gen=2 must NOT leak scope 1 empty_tiles into AllEmpty or Empty.
        assert_eq!(plan_parent_mip(&atlas, 0, parent, 2, 10, |_, _, _| true), MipPlanOutcome::NoCoverage);

        // Even with a scope-2 resident child, scope-1 empty siblings must be treated as Missing, not Empty.
        let AllocOutcome::Ready(s0) = atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile: children[0], dynamic: false },
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::CpuStatic,
                validated_seq: 10,
                scope_gen: 2,
                frame: 10,
                hidden_layers_mask: 0,
            },
            true,
        ) else {
            panic!("expected slot");
        };
        let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 0, parent, 2, 10, |_, _, _| true) else {
            panic!("expected PartialMip from scope-2 child only");
        };
        assert_eq!(job.result_origin, SlotOrigin::PartialMip { valid_mask: 0b0001, mip_depth: 1 });
        assert!(!job.authoritative);
        assert_eq!(job.quadrants[0], MipQuadrantSource::ChildSlot(s0));
    }

    #[test]
    fn partial_empty_without_seed_returns_no_coverage_but_surgical_erase_with_seed_synthesizes() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 9, tx: 2, ty: 3 };
        let children = parent.dyadic_children().expect("LOD 9 is dyadic");

        // 2 empty children + 2 missing children with no existing parent seed -> NoCoverage
        // (never allocates an all-transparent PartialMip that masks coarse ancestor fallback).
        atlas.mark_empty(0, children[0], 5);
        atlas.mark_empty(0, children[1], 5);
        assert_eq!(plan_parent_mip(&atlas, 0, parent, 1, 5, |_, _, _| false), MipPlanOutcome::NoCoverage);

        // With an existing parent seed_slot, surgically erasing 1 quadrant while 3 siblings are
        // untouched MUST still synthesize a CompleteMip clearing only the erased quadrant.
        let seed_slot = alloc_static(&mut atlas, 0, parent, SlotOrigin::CpuStatic, 4);
        atlas.clear_empty(0, children[1]);
        let MipPlanOutcome::Synthesize(job) = plan_parent_mip(&atlas, 0, parent, 1, 5, |_layer, tile, seq| tile != children[0] && seq >= 4) else {
            panic!("expected surgical erase CompleteMip");
        };
        assert_eq!(job.seed_slot, Some(seed_slot));
        assert_eq!(job.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(job.authoritative);
        assert_eq!(job.quadrants, [MipQuadrantSource::Empty, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]);
    }

    #[test]
    fn chained_partial_mip_preserves_stale_fallback_quadrant_via_keep_seed() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let parent = TileKey { lod: 10, tx: 5, ty: -1 };
        let children = parent.dyadic_children().expect("LOD 10 is dyadic");

        // Parent starts as clean CpuStatic at seq=5.
        let parent_slot = alloc_static(&mut atlas, 0, parent, SlotOrigin::CpuStatic, 5);
        // Edit at seq=8 dirties c00, c10, c01 (only c11 untouched); c00 arrives first.
        let s0 = alloc_static(&mut atlas, 0, children[0], SlotOrigin::CpuStatic, 8);
        let MipPlanOutcome::Synthesize(job1) = plan_parent_mip(&atlas, 0, parent, 1, 8, |_l, t, seq| t == children[3] && seq >= 5) else {
            panic!("expected 1st PartialMip");
        };
        assert_eq!(job1.seed_slot, Some(parent_slot));
        // c00 (fresh) + c11 (untouched) are valid; c10 and c01 are Missing -> KeepSeed fallback, NOT in valid_mask.
        assert_eq!(job1.result_origin, SlotOrigin::PartialMip { valid_mask: 0b1001, mip_depth: 1 });
        assert_eq!(job1.quadrants, [MipQuadrantSource::ChildSlot(s0), MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]);

        // Commit 1st PartialMip metadata into the parent slot.
        atlas.update_slot_origin(parent_slot, job1.result_origin, 8, LayerSlotKind::CoarseFallback);

        // Now c10 arrives at seq=9 while c01 is STILL missing (and c00/c11 remain valid at seq=8).
        let s1 = alloc_static(&mut atlas, 0, children[1], SlotOrigin::CpuStatic, 9);
        let MipPlanOutcome::Synthesize(job2) = plan_parent_mip(&atlas, 0, parent, 1, 9, |_l, t, seq| (t == children[0] || t == children[3]) && seq >= 8) else {
            panic!("expected 2nd chained PartialMip");
        };
        assert_eq!(job2.seed_slot, Some(parent_slot));
        // c00, c10, c11 are valid (0b1011); missing c01 MUST still KeepSeed (never wiped to Empty!) and stay unset in valid_mask.
        assert_eq!(job2.result_origin, SlotOrigin::PartialMip { valid_mask: 0b1011, mip_depth: 1 });
        assert!(!job2.authoritative);
        assert!(job2.needs_cpu_backfill);
        assert_eq!(
            job2.quadrants,
            [MipQuadrantSource::ChildSlot(s0), MipQuadrantSource::ChildSlot(s1), MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]
        );
    }

    #[test]
    fn upward_propagation_bridges_previously_empty_intermediate_parent_on_draw() {
        // Reproduces TRL-09-A edge case: coarse ancestors (94,0,0) and (95,0,0) are resident at seq=1,
        // intermediate parent (93,0,0) was previously empty (no slot in atlas), and artist draws a
        // new stroke in (92,0,0) at seq=2.
        let t92 = TileKey { lod: 92, tx: 0, ty: 0 };
        let t93 = t92.dyadic_parent().expect("92 -> 93 dyadic");
        let t94 = t93.dyadic_parent().expect("93 -> 94 dyadic");
        let t95 = t94.dyadic_parent().expect("94 -> 95 dyadic");
        assert_eq!((t93.lod, t94.lod, t95.lod), (93, 94, 95));
        let c92 = t93.dyadic_children().expect("93 children");
        assert_eq!(c92[0], t92);

        // Case A: All 3 sibling tiles at LOD 92 were previously visited and marked empty at seq=1.
        let mut atlas_a = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let s94_a = alloc_static(&mut atlas_a, 1, t94, SlotOrigin::CpuStatic, 1);
        let s95_a = alloc_static(&mut atlas_a, 1, t95, SlotOrigin::CpuStatic, 1);
        atlas_a.mark_empty(1, t93, 1);
        for &sib in &c92[1..] {
            atlas_a.mark_empty(1, sib, 1);
        }
        let s92_a = alloc_static(&mut atlas_a, 1, t92, SlotOrigin::CpuStatic, 2);

        // Must include non-resident intermediate (93,0,0) AND resident (94,0,0), (95,0,0) in ascending LOD,
        // and must NOT include non-resident (96,0,0) above top_resident.
        let targets = collect_upward_propagation_targets(&atlas_a, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME);
        assert_eq!(targets, vec![(1, t93), (1, t94), (1, t95)]);

        // HIC-07: mismatched scope_gen must return empty (never match scope-1 resident ancestors).
        assert!(collect_upward_propagation_targets(&atlas_a, &[(1, t92)], 2, MAX_MIP_SYNTH_PER_FRAME).is_empty());

        // No resident ancestors at all (even when intermediate parent is in empty_tiles) -> empty targets.
        let mut empty_only = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        empty_only.mark_empty(1, t93, 1);
        empty_only.mark_empty(1, t94, 1);
        assert!(collect_upward_propagation_targets(&empty_only, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME).is_empty());

        // Only t92 and its ancestors t93/t94/t95 were modified at seq=2; all other tiles remain valid at seq=1.
        let is_valid = |_lid: u8, tile: TileKey, seq: u64| seq >= 2 || (seq >= 1 && tile != t92 && tile != t93 && tile != t94 && tile != t95);

        // Step 1: (93,0,0) synthesizes CompleteMip(1) with [ChildSlot(s92), Empty, Empty, Empty].
        let MipPlanOutcome::Synthesize(j93) = plan_parent_mip(&atlas_a, 1, t93, 1, 2, is_valid) else {
            panic!("expected CompleteMip(1) for previously-empty intermediate (93,0,0)");
        };
        assert_eq!(j93.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(j93.authoritative);
        assert!(!j93.needs_cpu_backfill);
        assert_eq!(j93.seed_slot, None);
        assert_eq!(j93.quadrants, [MipQuadrantSource::ChildSlot(s92_a), MipQuadrantSource::Empty, MipQuadrantSource::Empty, MipQuadrantSource::Empty]);
        let s93_a = alloc_static(&mut atlas_a, 1, t93, j93.result_origin, 2);

        // Step 2: (94,0,0) sees fresh (93,0,0) CompleteMip(1) + 3 UntouchedSeed -> CompleteMip(2).
        let MipPlanOutcome::Synthesize(j94) = plan_parent_mip(&atlas_a, 1, t94, 1, 2, is_valid) else {
            panic!("expected CompleteMip(2) for resident (94,0,0)");
        };
        assert_eq!(j94.result_origin, SlotOrigin::CompleteMip { mip_depth: 2 });
        assert!(j94.authoritative);
        assert_eq!(j94.seed_slot, Some(s94_a));
        assert_eq!(j94.quadrants, [MipQuadrantSource::ChildSlot(s93_a), MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]);
        atlas_a.update_slot_origin(s94_a, j94.result_origin, 2, LayerSlotKind::Static);

        // Step 3: (95,0,0) sees fresh (94,0,0) CompleteMip(2) + 3 UntouchedSeed -> CompleteMip(3).
        let MipPlanOutcome::Synthesize(j95) = plan_parent_mip(&atlas_a, 1, t95, 1, 2, is_valid) else {
            panic!("expected CompleteMip(3) for resident (95,0,0)");
        };
        assert_eq!(j95.result_origin, SlotOrigin::CompleteMip { mip_depth: 3 });
        assert!(j95.authoritative);
        assert_eq!(j95.seed_slot, Some(s95_a));
        assert_eq!(j95.quadrants, [MipQuadrantSource::ChildSlot(s94_a), MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]);

        // Case B: Sibling tiles at LOD 92 were NEVER visited individually, ONLY (93,0,0) was marked empty at seq=1.
        // Untouched siblings inherit empty provenance from parent_empty_seq so (93,0,0) -> (94,0,0) -> (95,0,0)
        // STILL completes cleanly without stalling in PartialMip.
        let mut atlas_b = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let _s94_b = alloc_static(&mut atlas_b, 1, t94, SlotOrigin::CpuStatic, 1);
        let _s95_b = alloc_static(&mut atlas_b, 1, t95, SlotOrigin::CpuStatic, 1);
        atlas_b.mark_empty(1, t93, 1);
        let s92_b = alloc_static(&mut atlas_b, 1, t92, SlotOrigin::CpuStatic, 2);
        assert_eq!(collect_upward_propagation_targets(&atlas_b, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME), vec![(1, t93), (1, t94), (1, t95)]);

        let MipPlanOutcome::Synthesize(j93_b) = plan_parent_mip(&atlas_b, 1, t93, 1, 2, is_valid) else {
            panic!("expected CompleteMip(1) via parent_empty_seq");
        };
        assert_eq!(j93_b.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(j93_b.authoritative);
        assert_eq!(j93_b.quadrants, [MipQuadrantSource::ChildSlot(s92_b), MipQuadrantSource::Empty, MipQuadrantSource::Empty, MipQuadrantSource::Empty]);

        // If sibling c92[1] WAS also edited after seq=1 (not yet uploaded), parent_empty_seq must NOT mark it Empty.
        let is_valid_c1_dirty = |_lid: u8, tile: TileKey, seq: u64| seq >= 2 || (seq >= 1 && tile != t92 && tile != c92[1]);
        let MipPlanOutcome::Synthesize(j93_partial) = plan_parent_mip(&atlas_b, 1, t93, 1, 2, is_valid_c1_dirty) else {
            panic!("expected PartialMip when sibling c92[1] is dirty");
        };
        assert_eq!(j93_partial.result_origin, SlotOrigin::PartialMip { valid_mask: 0b1101, mip_depth: 1 });
        assert!(!j93_partial.authoritative);
        assert!(j93_partial.needs_cpu_backfill);

        // HIC-07: scope_gen=2 must NOT inherit scope-1 parent_empty_seq.
        assert_eq!(plan_parent_mip(&atlas_b, 1, t93, 2, 2, |_, _, _| true), MipPlanOutcome::NoCoverage);

        // Multi-gap bridge: only (95,0,0) resident while BOTH (93,0,0) and (94,0,0) were previously empty.
        let mut atlas_gap = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let _s95_gap = alloc_static(&mut atlas_gap, 1, t95, SlotOrigin::CpuStatic, 1);
        atlas_gap.mark_empty(1, t93, 1);
        atlas_gap.mark_empty(1, t94, 1);
        let _s92_gap = alloc_static(&mut atlas_gap, 1, t92, SlotOrigin::CpuStatic, 2);
        assert_eq!(collect_upward_propagation_targets(&atlas_gap, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME), vec![(1, t93), (1, t94), (1, t95)]);

        // Unbridgeable gap: (94,0,0) resident at seq=1, (95,0,0)/(96,0,0) never visited (neither empty nor
        // covered siblings), and (97,0,0) overview-pinned at seq=1 -> must stop at (94,0,0) rather than
        // synthesizing unseeded PartialMip slots at (95,0,0)/(96,0,0).
        let t96 = t95.dyadic_parent().expect("95 -> 96 dyadic");
        let t97 = t96.dyadic_parent().expect("96 -> 97 dyadic");
        let mut atlas_overview = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let _s94_ov = alloc_static(&mut atlas_overview, 1, t94, SlotOrigin::CpuStatic, 1);
        let _s97_ov = alloc_static(&mut atlas_overview, 1, t97, SlotOrigin::CpuStatic, 1);
        atlas_overview.mark_empty(1, t93, 1);
        let _s92_ov = alloc_static(&mut atlas_overview, 1, t92, SlotOrigin::CpuStatic, 2);
        assert_eq!(collect_upward_propagation_targets(&atlas_overview, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME), vec![(1, t93), (1, t94)]);

        // Unedited zoom-in: uploading (93,0,0) at seq=1 beneath already-satisfied (94,0,0) and (97,0,0)
        // at seq=1 must return empty (0 wasted mip budget).
        let mut atlas_zoom = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let _z94 = alloc_static(&mut atlas_zoom, 0, t94, SlotOrigin::CpuStatic, 1);
        let _z97 = alloc_static(&mut atlas_zoom, 0, t97, SlotOrigin::CpuStatic, 1);
        let _z93 = alloc_static(&mut atlas_zoom, 0, t93, SlotOrigin::CpuStatic, 1);
        assert!(collect_upward_propagation_targets(&atlas_zoom, &[(0, t93)], 1, MAX_MIP_SYNTH_PER_FRAME).is_empty());

        // Non-authoritative PartialMip ancestor at the same seq=2 STILL gets targeted when a child arrives.
        let mut atlas_partial = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let _p94 = alloc_static(&mut atlas_partial, 1, t94, SlotOrigin::PartialMip { valid_mask: 0b1110, mip_depth: 1 }, 2);
        atlas_partial.mark_empty(1, t93, 1);
        let _p92 = alloc_static(&mut atlas_partial, 1, t92, SlotOrigin::CpuStatic, 2);
        assert_eq!(collect_upward_propagation_targets(&atlas_partial, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME), vec![(1, t93), (1, t94)]);
    }

    #[test]
    fn upward_propagation_through_non_resident_intermediate_handles_erase_all_empty_and_no_coverage() {
        let t92 = TileKey { lod: 92, tx: 0, ty: 0 };
        let t93 = t92.dyadic_parent().expect("92 -> 93 dyadic");
        let t94 = t93.dyadic_parent().expect("93 -> 94 dyadic");
        let t95 = t94.dyadic_parent().expect("94 -> 95 dyadic");
        let c92 = t93.dyadic_children().expect("93 children");
        let is_valid = |_lid: u8, tile: TileKey, seq: u64| seq >= 2 || (seq >= 1 && tile != t92 && tile != t93 && tile != t94 && tile != t95);

        // Subcase A: (93,0,0) is non-resident (evicted), (94,0,0) & (95,0,0) are resident at seq=1,
        // siblings c92[1..4] are known empty at seq=1, and artist erases the sole stroke in (92,0,0) at seq=2.
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let s94 = alloc_static(&mut atlas, 1, t94, SlotOrigin::CpuStatic, 1);
        let s95 = alloc_static(&mut atlas, 1, t95, SlotOrigin::CpuStatic, 1);
        for &sib in &c92[1..] {
            atlas.mark_empty(1, sib, 1);
        }
        atlas.mark_empty(1, t92, 2);

        let targets = collect_upward_propagation_targets(&atlas, &[(1, t92)], 1, MAX_MIP_SYNTH_PER_FRAME);
        assert_eq!(targets, vec![(1, t93), (1, t94), (1, t95)]);

        // Step 1: (93,0,0) sees all 4 children empty -> AllEmpty (0 GPU slots allocated!).
        assert_eq!(plan_parent_mip(&atlas, 1, t93, 1, 2, is_valid), MipPlanOutcome::AllEmpty);
        atlas.mark_empty(1, t93, 2);
        assert!(atlas.peek_slot(LayerTileSlotKey { layer_id: 1, tile: t93, dynamic: false }).is_none());

        // Step 2: (94,0,0) clears quadrant 0 surgically while keeping untouched quadrants 1..3.
        let MipPlanOutcome::Synthesize(j94) = plan_parent_mip(&atlas, 1, t94, 1, 2, is_valid) else {
            panic!("expected surgical erase CompleteMip(1) for (94,0,0)");
        };
        assert_eq!(j94.result_origin, SlotOrigin::CompleteMip { mip_depth: 1 });
        assert!(j94.authoritative);
        assert_eq!(j94.seed_slot, Some(s94));
        assert_eq!(j94.quadrants, [MipQuadrantSource::Empty, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]);
        atlas.update_slot_origin(s94, j94.result_origin, 2, LayerSlotKind::Static);

        // Step 3: (95,0,0) updates from refreshed (94,0,0) CompleteMip(1) -> CompleteMip(2).
        let MipPlanOutcome::Synthesize(j95) = plan_parent_mip(&atlas, 1, t95, 1, 2, is_valid) else {
            panic!("expected CompleteMip(2) for (95,0,0)");
        };
        assert_eq!(j95.result_origin, SlotOrigin::CompleteMip { mip_depth: 2 });
        assert!(j95.authoritative);
        assert_eq!(j95.seed_slot, Some(s95));
        assert_eq!(j95.quadrants, [MipQuadrantSource::ChildSlot(s94), MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed, MipQuadrantSource::KeepSeed]);

        // Subcase B: (93,0,0) is non-resident and NOT marked empty, siblings c92[1..4] are unknown,
        // and (92,0,0) is erased to empty -> unbridgeable gap returns empty targets and plan_parent_mip
        // returns NoCoverage at both (93,0,0) and (94,0,0) (never allocates an all-transparent PartialMip
        // masking coarse ancestor pixels).
        let mut atlas_unknown = PerLayerTileAtlas::new(AtlasConfig::desktop(8192, 256), 1);
        let _s94_u = alloc_static(&mut atlas_unknown, 2, t94, SlotOrigin::CpuStatic, 1);
        atlas_unknown.mark_empty(2, t92, 2);

        assert!(collect_upward_propagation_targets(&atlas_unknown, &[(2, t92)], 1, MAX_MIP_SYNTH_PER_FRAME).is_empty());
        assert_eq!(plan_parent_mip(&atlas_unknown, 2, t93, 1, 2, is_valid), MipPlanOutcome::NoCoverage);
        assert_eq!(plan_parent_mip(&atlas_unknown, 2, t94, 1, 2, is_valid), MipPlanOutcome::NoCoverage);
    }
}
