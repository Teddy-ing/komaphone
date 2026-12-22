//! Dyadic `2:1` GPU zoom-out mip pyramid planner (`TRL-09-A`).
//!
//! Strictly operates on exact `2:1` dyadic transitions (`TileKey::dyadic_children() == Some(...)`),
//! skipping cross-depth `1.5625×` boundaries. Distinguishes authoritative `CompleteMip`
//! (`mip_depth <= 3`), non-authoritative `PartialMip` (queues CPU static backfill), surgical
//! untouched-sibling preservation, `O(depth)` upward propagation across resident ancestors, and
//! a hard per-frame cap (`MAX_MIP_SYNTH_PER_FRAME = 32`).
// Phase A self-contained module; wired into `WorldGpu` in Phase B.
#![allow(dead_code)]

use std::collections::BTreeSet;

use photocraft_engine::scene::spatial::TileKey;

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
        SlotOrigin::CpuStatic => true,
        SlotOrigin::CompleteMip { mip_depth } => mip_depth <= MAX_AUTHORITATIVE_MIP_DEPTH,
        SlotOrigin::PartialMip { .. } | SlotOrigin::Dynamic | SlotOrigin::PostCommitHandoff => false,
    }
}

/// Return the effective mip depth of a clean child slot (`0` for `CpuStatic`, `d` for `CompleteMip`).
/// `PartialMip`, `Dynamic`, and `PostCommitHandoff` slots are never promoted as clean mip inputs.
#[inline]
pub(crate) const fn child_mip_depth(origin: SlotOrigin) -> Option<u8> {
    match origin {
        SlotOrigin::CpuStatic => Some(0),
        SlotOrigin::CompleteMip { mip_depth } => Some(mip_depth),
        SlotOrigin::PartialMip { .. } | SlotOrigin::Dynamic | SlotOrigin::PostCommitHandoff => None,
    }
}

/// Plan GPU dyadic mip synthesis for `(layer_id, parent)` against the current `atlas`.
///
/// `is_tile_valid_at_seq(layer_id, tile, seq)` returns `true` when `tile` on `layer_id` has had
/// zero edits after `seq` (i.e. pixels rendered at `seq` remain exact at `required_seq`).
/// This enables both reusing unmodified resident children and surgical untouched-sibling
/// promotion from an already-resident parent `seed_slot`.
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
            SlotOrigin::CpuStatic => {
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

/// Collect already-resident dyadic ancestor tiles that should be updated after `changed_tiles`
/// were uploaded or edited, walking `O(depth)` upward via `dyadic_parent()` and stopping at
/// cross-depth `1.5625×` boundaries.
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
    for &(layer_id, start_tile) in changed_tiles {
        let mut cursor = start_tile;
        while let Some(parent) = cursor.dyadic_parent() {
            let key = LayerTileSlotKey { layer_id, tile: parent, dynamic: false };
            if let Some((_, meta)) = atlas.peek_slot(key)
                && meta.scope_gen == scope_gen
            {
                visited.insert((parent.lod, layer_id, parent.tx, parent.ty));
            }
            cursor = parent;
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
    use photocraft_engine::scene::spatial::MAX_TILE_LOD;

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
}
