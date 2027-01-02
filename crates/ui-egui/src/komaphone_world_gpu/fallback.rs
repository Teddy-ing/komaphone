//! Per-layer Layer-A (coarse ancestor) and Layer-B (finer child) fallback resolution,
//! freshness checks, rapid-zoom parent prefetch, and animated-media pre-registration.
//!
//! Operates strictly on `(scope_gen, layer_id, tile)` with zero `layers_vis_gen` or
//! `EW-03` stale-visibility placeholder hacks.

use std::collections::BTreeSet;
use std::sync::Arc;

use photocraft_engine::scene::Viewport;
use photocraft_engine::scene::shared::{Edit, LAYER_COUNT, WorldState, media::MediaFrame};
use photocraft_engine::scene::spatial::{MAX_TILE_LOD, TileKey, WorldRect, fallback_quads, tile_bounds_for_rect};
use photocraft_engine::world_tiles::{LayerTileKey, RgbaFrame, WorldTileManager};

use super::atlas::{LayerSlotKind, LayerSlotMeta, LayerTileSlotKey, PerLayerTileAtlas, SlotAllocRequest, SlotOrigin};
use super::mip::MAX_AUTHORITATIVE_MIP_DEPTH;
use super::{PendingUpload, RAPID_ZOOM_PARENT_PREFETCH_CAP, Result, WorldGpu};

/// Maximum octave delta above `target.lod` for a valid Layer-A coarse ancestor backdrop to mark
/// `fully_covered = true` without triggering `ColdCoarse` (`target.lod + 2`) previews (`SKIP-04`).
const MAX_BACKDROP_FULLY_COVERED_LOD_DELTA: u8 = 2;
/// Maximum octave delta above `target.lod` permitted for Layer-A coarse ancestor fallback (`EW24-01`).
/// Matches `has_fresher_layer_fallback`'s `1..=4` window and caps texel stretch to `<= 16x`,
/// eliminating both LOD 95..97 solid/gradient blocks (`C23-01A`) and `+5`-octave stair-stepping (`C23-06`).
const MAX_LAYER_A_FALLBACK_LOD_DELTA: u8 = 4;
/// Lowest LOD belonging to depth 0 (`64x..=1x` are LODs `88..=94`; overviews are `95..=97`).
/// Deep zoom (`target.lod < 88`, depths `1..=12`) strictly enforces `MAX_LAYER_A_FALLBACK_LOD_DELTA`
/// to preserve `C23-01A` / `EW24-01` spiral protection (`GPU-01`).
const DEPTH_0_MIN_LOD: u8 = 88;
/// Lowest LOD eligible for the depth-0 last-resort `pinned_overview` fallback (`LOD 96/97`, `GPU-01`).
const PINNED_OVERVIEW_FALLBACK_MIN_LOD: u8 = MAX_TILE_LOD.saturating_sub(1);

#[derive(Clone, Copy, Default)]
pub(super) struct FallbackResult {
    pub(super) drew_any: bool,
    pub(super) fully_covered: bool,
    pub(super) had_overlap: bool,
}

#[derive(Default)]
struct LayerABackdrop {
    quads: Vec<(WorldRect, [f32; 4], u32)>,
    all_valid: bool,
    min_seq: u64,
    lod: Option<u8>,
}

pub(super) struct LayerFallbackCtx<'a> {
    pub layer_id: u8,
    pub target: TileKey,
    pub view: &'a Viewport,
    pub scope_gen: u64,
    pub frame: u64,
    pub hidden_layers_mask: u8,
}

struct BackdropCandidate {
    valid_full: bool,
    full: bool,
    all_valid: bool,
    min_seq: u64,
    lod: u8,
    quads: Vec<(TileKey, WorldRect, [f32; 4])>,
}

impl WorldGpu {
    pub(super) fn try_draw_layer_fallback(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        child_quad_budget: &mut usize,
    ) -> Result<FallbackResult> {
        let backdrop = self.collect_layer_a_backdrop(mgr, ctx, uploads, static_uploads_used)?;
        let (child_quads, children_full, children_all_valid) = self.collect_layer_b_children(
            mgr,
            ctx,
            backdrop.quads.is_empty(),
            backdrop.all_valid,
            backdrop.min_seq,
            uploads,
            static_uploads_used,
            child_quad_budget,
        )?;

        let layout = self.atlas.layout();
        let Some(batch) = self.layer_quads.get_mut(usize::from(ctx.layer_id)) else {
            return Ok(FallbackResult::default());
        };
        let drew_backdrop = !children_full && !backdrop.quads.is_empty();
        if drew_backdrop {
            for &(rect, local_uv, slot) in &backdrop.quads {
                batch.push_slot_rect(rect, local_uv, slot, layout, ctx.view)?;
            }
        }
        for &(rect, local_uv, slot) in &child_quads {
            batch.push_slot_rect(rect, local_uv, slot, layout, ctx.view)?;
        }
        let backdrop_covers_target =
            backdrop.all_valid && backdrop.lod.is_some_and(|lod| lod <= ctx.target.lod.saturating_add(MAX_BACKDROP_FULLY_COVERED_LOD_DELTA));
        Ok(FallbackResult {
            drew_any: drew_backdrop || !child_quads.is_empty(),
            fully_covered: backdrop_covers_target || children_all_valid,
            had_overlap: drew_backdrop && !child_quads.is_empty(),
        })
    }

    fn collect_layer_a_backdrop(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) -> Result<LayerABackdrop> {
        let max_f_lod = ctx.target.lod.saturating_add(MAX_LAYER_A_FALLBACK_LOD_DELTA).min(MAX_TILE_LOD);
        let has_primary_ancestor_lod = (ctx.target.lod.saturating_add(1)..=max_f_lod)
            .any(|f_lod| self.atlas.has_resident_layer_lod(ctx.scope_gen, ctx.layer_id, f_lod) || mgr.has_cpu_cached_layer_lod(ctx.layer_id, f_lod));
        let overview_start_lod = ctx.target.lod.saturating_add(1).max(PINNED_OVERVIEW_FALLBACK_MIN_LOD);
        let has_pinned_overview_fallback_lod = ctx.target.lod >= DEPTH_0_MIN_LOD
            && overview_start_lod <= MAX_TILE_LOD
            && (overview_start_lod..=MAX_TILE_LOD).any(|f_lod| self.atlas.has_resident_layer_lod(ctx.scope_gen, ctx.layer_id, f_lod));
        if !has_primary_ancestor_lod && !has_pinned_overview_fallback_lod {
            return Ok(LayerABackdrop::default());
        }
        if has_primary_ancestor_lod {
            #[cfg(test)]
            let mut empty_queries = 0usize;
            let target_populated = !is_layer_tile_empty_fast(
                mgr,
                &self.atlas,
                ctx.scope_gen,
                LayerTileKey::new(ctx.target, ctx.layer_id),
                #[cfg(test)]
                &mut empty_queries,
            );
            let remaining_uploads = self.budget.max_uploads_per_frame.saturating_sub(*static_uploads_used);
            let best_backdrop = self.find_best_backdrop_candidate(
                mgr,
                ctx,
                target_populated,
                remaining_uploads,
                #[cfg(test)]
                &mut empty_queries,
            );
            #[cfg(test)]
            {
                self.fallback_spatial_queries = self.fallback_spatial_queries.saturating_add(empty_queries);
            }
            if let Some(best_backdrop) = best_backdrop {
                let primary = self.materialize_backdrop_quads(mgr, ctx, target_populated, best_backdrop, uploads, static_uploads_used)?;
                if primary.lod.is_some() {
                    return Ok(primary);
                }
            }
        }
        // Last-resort depth-0 fallback (`GPU-01` Option A): ONLY when the primary `1..=4` pass
        // yields zero coverage at depth 0 (`target.lod >= 88`), allow resident `pinned_overview`
        // (`LOD 96/97`) slots with `all_valid = false` / `fully_covered = false` so urgent
        // `ColdCoarse`/target bakes still run at top priority and rapid zoom-outs never flash white.
        if has_pinned_overview_fallback_lod && let Some(overview_backdrop) = self.find_pinned_overview_backdrop_candidate(mgr, ctx, overview_start_lod) {
            return Ok(self.materialize_pinned_overview_backdrop_quads(mgr, ctx, overview_backdrop));
        }
        Ok(LayerABackdrop::default())
    }

    fn find_best_backdrop_candidate(
        &self,
        mgr: &WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        target_populated: bool,
        remaining_uploads: usize,
        #[cfg(test)] empty_queries: &mut usize,
    ) -> Option<BackdropCandidate> {
        let layer_id = ctx.layer_id;
        let target = ctx.target;
        let scope_gen = ctx.scope_gen;
        let cur_seq = mgr.layer_edit_seq(layer_id);

        let target_rect = target.logical_rect();
        let inclusive = WorldRect {
            min_x: target_rect.min_x,
            min_y: target_rect.min_y,
            max_x: target_rect.max_x.saturating_sub(1).max(target_rect.min_x),
            max_y: target_rect.max_y.saturating_sub(1).max(target_rect.min_y),
        };
        let mut best_backdrop: Option<BackdropCandidate> = None;

        let max_f_lod = target.lod.saturating_add(MAX_LAYER_A_FALLBACK_LOD_DELTA).min(MAX_TILE_LOD);
        for f_lod in target.lod.saturating_add(1)..=max_f_lod {
            if !self.atlas.has_resident_layer_lod(scope_gen, layer_id, f_lod) && !mgr.has_cpu_cached_layer_lod(layer_id, f_lod) {
                continue;
            }
            let allow_provisional_dyn = (1..=3).contains(&f_lod.saturating_sub(target.lod));
            let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(inclusive, f_lod);
            let nx = tx1.saturating_sub(tx0).saturating_add(1);
            let ny = ty1.saturating_sub(ty0).saturating_add(1);
            if nx <= 0
                || ny <= 0
                || nx.saturating_mul(ny) > 4
                || !self.lod_has_any_resident(mgr, layer_id, scope_gen, f_lod, tx0, tx1, ty0, ty1, allow_provisional_dyn)
            {
                continue;
            }
            let quads = fallback_quads(target, f_lod, 4);
            if quads.is_empty() {
                continue;
            }
            let mut resolved_count = 0usize;
            let mut all_valid = true;
            let mut min_seq = u64::MAX;
            let mut uploads_needed = 0usize;
            for &(fkey, _, _) in &quads {
                let flkey = LayerTileKey::new(fkey, layer_id);
                let stat = self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).filter(|(_, m)| m.scope_gen == scope_gen);
                let dynm = peek_fallback_dynamic_slot(&self.atlas, layer_id, fkey, scope_gen, allow_provisional_dyn);
                let stat_valid =
                    stat.is_some_and(|(_, m)| !matches!(m.origin, SlotOrigin::PartialMip { .. }) && mgr.is_layer_tile_valid_at(flkey, m.validated_seq));
                let dyn_valid = dynm.is_some_and(|(_, m)| !m.provisional && mgr.is_layer_tile_valid_at(flkey, m.validated_seq));
                if stat_valid || dyn_valid {
                    resolved_count += 1;
                    min_seq = min_seq.min(cur_seq);
                    continue;
                }
                if target_populated
                    && is_layer_tile_empty_fast(
                        mgr,
                        &self.atlas,
                        scope_gen,
                        flkey,
                        #[cfg(test)]
                        empty_queries,
                    )
                {
                    resolved_count += 1;
                    min_seq = min_seq.min(cur_seq);
                    continue;
                }
                let gpu_stale = best_resident_meta(stat, dynm);
                let cpu_any = mgr.get_any_layer_tile(flkey);
                if uploads_needed < remaining_uploads && mgr.has_valid_layer_tile(flkey) {
                    resolved_count += 1;
                    uploads_needed += 1;
                    min_seq = min_seq.min(cur_seq);
                } else if let Some((_, m)) = gpu_stale
                    && cpu_any.as_ref().is_none_or(|c| m.validated_seq >= c.validated_seq)
                {
                    resolved_count += 1;
                    all_valid = false;
                    min_seq = min_seq.min(m.validated_seq);
                } else if uploads_needed < remaining_uploads
                    && let Some(cpu) = cpu_any
                {
                    resolved_count += 1;
                    if cpu.rgba8.is_some() {
                        uploads_needed += 1;
                    }
                    all_valid = false;
                    min_seq = min_seq.min(cpu.validated_seq);
                } else if let Some((_, m)) = gpu_stale {
                    resolved_count += 1;
                    all_valid = false;
                    min_seq = min_seq.min(m.validated_seq);
                } else {
                    all_valid = false;
                }
            }
            if resolved_count == 0 {
                continue;
            }
            let full = resolved_count == quads.len();
            let valid_full = full && all_valid;
            let rank = (valid_full, full, all_valid, std::cmp::Reverse(f_lod), min_seq);
            let better = best_backdrop.as_ref().is_none_or(|b| rank > (b.valid_full, b.full, b.all_valid, std::cmp::Reverse(b.lod), b.min_seq));
            if better {
                best_backdrop = Some(BackdropCandidate { valid_full, full, all_valid, min_seq, lod: f_lod, quads });
                if valid_full {
                    break;
                }
            }
        }
        best_backdrop
    }

    #[allow(clippy::too_many_arguments)]
    fn lod_has_any_resident(
        &self,
        mgr: &WorldTileManager,
        layer_id: u8,
        scope_gen: u64,
        f_lod: u8,
        tx0: i128,
        tx1: i128,
        ty0: i128,
        ty1: i128,
        allow_provisional_dyn: bool,
    ) -> bool {
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let fkey = TileKey { lod: f_lod, tx, ty };
                let flkey = LayerTileKey::new(fkey, layer_id);
                if self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).is_some_and(|(_, m)| m.scope_gen == scope_gen)
                    || peek_fallback_dynamic_slot(&self.atlas, layer_id, fkey, scope_gen, allow_provisional_dyn).is_some()
                    || mgr.get_any_layer_tile(flkey).is_some()
                {
                    return true;
                }
            }
        }
        false
    }

    fn materialize_backdrop_quads(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        target_populated: bool,
        candidate: BackdropCandidate,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) -> Result<LayerABackdrop> {
        let layer_id = ctx.layer_id;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let cur_seq = mgr.layer_edit_seq(layer_id);
        let assets_gen = mgr.patch_assets_gen();

        let mut backdrop_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let candidate_lod = candidate.lod;
        let allow_provisional_dyn = (1..=3).contains(&candidate_lod.saturating_sub(ctx.target.lod));
        let quads = candidate.quads;
        let expected = quads.len();
        let mut resolved = 0usize;
        let mut all_valid = true;
        let mut min_seq = u64::MAX;
        for (fkey, rect, uv) in quads {
            let flkey = LayerTileKey::new(fkey, layer_id);
            let stat = self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).filter(|(_, m)| m.scope_gen == scope_gen);
            let dynm = peek_fallback_dynamic_slot(&self.atlas, layer_id, fkey, scope_gen, allow_provisional_dyn);
            if let Some((_, m)) = stat
                && !matches!(m.origin, SlotOrigin::PartialMip { .. })
                && mgr.is_layer_tile_valid_at(flkey, m.validated_seq)
                && let Some((slot, _)) = self.atlas.get_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }, frame)
            {
                backdrop_quads.push((rect, uv, slot));
                resolved += 1;
                min_seq = min_seq.min(cur_seq);
                continue;
            }
            if let Some((_, m)) = dynm
                && !m.provisional
                && mgr.is_layer_tile_valid_at(flkey, m.validated_seq)
                && let Some((slot, _)) = self.atlas.get_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: true }, frame)
            {
                backdrop_quads.push((rect, uv, slot));
                resolved += 1;
                min_seq = min_seq.min(cur_seq);
                continue;
            }
            #[cfg(test)]
            let mut empty_queries = 0usize;
            let is_empty = target_populated
                && is_layer_tile_empty_fast(
                    mgr,
                    &self.atlas,
                    scope_gen,
                    flkey,
                    #[cfg(test)]
                    &mut empty_queries,
                );
            #[cfg(test)]
            {
                self.fallback_spatial_queries = self.fallback_spatial_queries.saturating_add(empty_queries);
            }
            if is_empty {
                resolved += 1;
                min_seq = min_seq.min(cur_seq);
                continue;
            }
            let gpu_stale = best_resident_meta(stat, dynm);
            let cpu_any = mgr.get_any_layer_tile(flkey);
            if *static_uploads_used < self.budget.max_uploads_per_frame
                && let Some(cpu) = mgr.get_valid_layer_tile(flkey)
            {
                if let Some(rgba8) = cpu.rgba8 {
                    if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                        key: LayerTileSlotKey { layer_id, tile: fkey, dynamic: false },
                        kind: LayerSlotKind::CoarseFallback,
                        origin: SlotOrigin::CpuStatic,
                        validated_seq: cpu.validated_seq,
                        scope_gen,
                        frame,
                        hidden_layers_mask: ctx.hidden_layers_mask,
                    })? {
                        self.atlas.set_pending_assets(slot, cpu.pending_assets, assets_gen);
                        uploads.push(PendingUpload { slot, rgba8 });
                        *static_uploads_used += 1;
                        backdrop_quads.push((rect, uv, slot));
                        resolved += 1;
                        min_seq = min_seq.min(cpu.validated_seq);
                    } else {
                        all_valid = false;
                    }
                } else {
                    resolved += 1;
                    min_seq = min_seq.min(cpu.validated_seq);
                }
            } else if let Some((_, meta)) = gpu_stale
                && cpu_any.as_ref().is_none_or(|c| meta.validated_seq >= c.validated_seq)
                && let Some((slot, _)) = self.atlas.get_slot(meta.key, frame)
            {
                backdrop_quads.push((rect, uv, slot));
                resolved += 1;
                all_valid = false;
                min_seq = min_seq.min(meta.validated_seq);
            } else if *static_uploads_used < self.budget.max_uploads_per_frame
                && let Some(cpu) = cpu_any
            {
                if let Some(rgba8) = cpu.rgba8 {
                    if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                        key: LayerTileSlotKey { layer_id, tile: fkey, dynamic: false },
                        kind: LayerSlotKind::CoarseFallback,
                        origin: SlotOrigin::CpuStatic,
                        validated_seq: cpu.validated_seq,
                        scope_gen,
                        frame,
                        hidden_layers_mask: ctx.hidden_layers_mask,
                    })? {
                        self.atlas.set_pending_assets(slot, cpu.pending_assets, assets_gen);
                        uploads.push(PendingUpload { slot, rgba8 });
                        *static_uploads_used += 1;
                        backdrop_quads.push((rect, uv, slot));
                        resolved += 1;
                        all_valid = false;
                        min_seq = min_seq.min(cpu.validated_seq);
                    } else {
                        all_valid = false;
                    }
                } else {
                    resolved += 1;
                    all_valid = false;
                    min_seq = min_seq.min(cpu.validated_seq);
                }
            } else if let Some((_, meta)) = gpu_stale
                && let Some((slot, _)) = self.atlas.get_slot(meta.key, frame)
            {
                backdrop_quads.push((rect, uv, slot));
                resolved += 1;
                all_valid = false;
                min_seq = min_seq.min(meta.validated_seq);
            } else {
                all_valid = false;
            }
        }
        let backdrop_full = resolved == expected && expected > 0;
        let backdrop_all_valid = backdrop_full && all_valid;
        let backdrop_min_seq = if resolved == 0 { 0 } else { min_seq };
        let lod = (resolved > 0).then_some(candidate_lod);
        Ok(LayerABackdrop { quads: backdrop_quads, all_valid: backdrop_all_valid, min_seq: backdrop_min_seq, lod })
    }

    fn find_pinned_overview_backdrop_candidate(&self, mgr: &WorldTileManager, ctx: &LayerFallbackCtx<'_>, start_lod: u8) -> Option<BackdropCandidate> {
        let layer_id = ctx.layer_id;
        let target = ctx.target;
        let scope_gen = ctx.scope_gen;
        if target.lod < DEPTH_0_MIN_LOD || !(PINNED_OVERVIEW_FALLBACK_MIN_LOD..=MAX_TILE_LOD).contains(&start_lod) {
            return None;
        }
        let cur_seq = mgr.layer_edit_seq(layer_id);

        let target_rect = target.logical_rect();
        let inclusive = WorldRect {
            min_x: target_rect.min_x,
            min_y: target_rect.min_y,
            max_x: target_rect.max_x.saturating_sub(1).max(target_rect.min_x),
            max_y: target_rect.max_y.saturating_sub(1).max(target_rect.min_y),
        };
        let mut best_backdrop: Option<BackdropCandidate> = None;

        for f_lod in start_lod..=MAX_TILE_LOD {
            if !self.atlas.has_resident_layer_lod(scope_gen, layer_id, f_lod) {
                continue;
            }
            let bounds @ (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(inclusive, f_lod);
            let nx = tx1.saturating_sub(tx0).saturating_add(1);
            let ny = ty1.saturating_sub(ty0).saturating_add(1);
            if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > 4 || !self.lod_has_any_pinned_overview(layer_id, scope_gen, f_lod, bounds) {
                continue;
            }
            let quads = fallback_quads(target, f_lod, 4);
            if quads.is_empty() {
                continue;
            }
            let mut resolved_count = 0usize;
            let mut all_valid = true;
            let mut min_seq = u64::MAX;
            for &(fkey, _, _) in &quads {
                let flkey = LayerTileKey::new(fkey, layer_id);
                let stat = self
                    .atlas
                    .peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false })
                    .filter(|(_, m)| m.scope_gen == scope_gen && m.pinned_overview);
                if let Some((_, m)) = stat {
                    resolved_count += 1;
                    if !matches!(m.origin, SlotOrigin::PartialMip { .. }) && mgr.is_layer_tile_valid_at(flkey, m.validated_seq) {
                        min_seq = min_seq.min(cur_seq);
                    } else {
                        all_valid = false;
                        min_seq = min_seq.min(m.validated_seq);
                    }
                } else {
                    all_valid = false;
                }
            }
            if resolved_count == 0 {
                continue;
            }
            let full = resolved_count == quads.len();
            let valid_full = full && all_valid;
            let rank = (valid_full, full, all_valid, std::cmp::Reverse(f_lod), min_seq);
            let better = best_backdrop.as_ref().is_none_or(|b| rank > (b.valid_full, b.full, b.all_valid, std::cmp::Reverse(b.lod), b.min_seq));
            if better {
                best_backdrop = Some(BackdropCandidate { valid_full, full, all_valid, min_seq, lod: f_lod, quads });
                if valid_full {
                    break;
                }
            }
        }
        best_backdrop
    }

    fn lod_has_any_pinned_overview(&self, layer_id: u8, scope_gen: u64, f_lod: u8, bounds: (i128, i128, i128, i128)) -> bool {
        let (tx0, tx1, ty0, ty1) = bounds;
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                let fkey = TileKey { lod: f_lod, tx, ty };
                if self
                    .atlas
                    .peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false })
                    .is_some_and(|(_, m)| m.scope_gen == scope_gen && m.pinned_overview)
                {
                    return true;
                }
            }
        }
        false
    }

    fn materialize_pinned_overview_backdrop_quads(
        &mut self,
        mgr: &WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        candidate: BackdropCandidate,
    ) -> LayerABackdrop {
        let layer_id = ctx.layer_id;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let cur_seq = mgr.layer_edit_seq(layer_id);

        let mut backdrop_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let mut resolved = 0usize;
        let mut min_seq = u64::MAX;
        for (fkey, rect, uv) in candidate.quads {
            let skey = LayerTileSlotKey { layer_id, tile: fkey, dynamic: false };
            if let Some((_, m)) = self.atlas.peek_slot(skey).filter(|(_, m)| m.scope_gen == scope_gen && m.pinned_overview)
                && let Some((slot, _)) = self.atlas.get_slot(skey, frame)
            {
                let flkey = LayerTileKey::new(fkey, layer_id);
                let is_valid = !matches!(m.origin, SlotOrigin::PartialMip { .. }) && mgr.is_layer_tile_valid_at(flkey, m.validated_seq);
                backdrop_quads.push((rect, uv, slot));
                resolved += 1;
                min_seq = min_seq.min(if is_valid { cur_seq } else { m.validated_seq });
            }
        }
        let backdrop_min_seq = if resolved == 0 { 0 } else { min_seq };
        let lod = (resolved > 0).then_some(candidate.lod);
        // Last-resort pinned-overview fallback ALWAYS reports `all_valid = false` (and exceeds
        // `MAX_BACKDROP_FULLY_COVERED_LOD_DELTA`), guaranteeing `fully_covered = false` so urgent
        // `ColdCoarse`/target-LOD bakes always run at top priority (`GPU-01`).
        LayerABackdrop { quads: backdrop_quads, all_valid: false, min_seq: backdrop_min_seq, lod }
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(super) fn collect_layer_b_children(
        &mut self,
        mgr: &mut WorldTileManager,
        ctx: &LayerFallbackCtx<'_>,
        backdrop_empty: bool,
        backdrop_all_valid: bool,
        backdrop_min_seq: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        child_quad_budget: &mut usize,
    ) -> Result<(Vec<(WorldRect, [f32; 4], u32)>, bool, bool)> {
        let layer_id = ctx.layer_id;
        let target = ctx.target;
        let scope_gen = ctx.scope_gen;
        let frame = ctx.frame;
        let assets_gen = mgr.patch_assets_gen();

        let mut child_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let mut children_full = false;
        let mut children_all_valid = false;
        if *child_quad_budget == 0 {
            return Ok((child_quads, children_full, children_all_valid));
        }

        let mut target_populated: Option<bool> = None;

        for step in 1u8..=4u8 {
            let Some(child_lod) = target.lod.checked_sub(step) else {
                break;
            };
            // O(1) skip for child LODs with zero resident GPU or CPU tiles on `layer_id`.
            if !self.atlas.has_resident_layer_lod(scope_gen, layer_id, child_lod) && !mgr.has_cpu_cached_layer_lod(layer_id, child_lod) {
                continue;
            }
            let quads = fallback_quads(target, child_lod, 256);
            if quads.is_empty() {
                continue;
            }
            // Fast in-memory residency check before touching the spatial index; if none of the
            // child quads have resident pixels, charge the cold-probe cap and skip spatial queries.
            let any_resident_quad = quads.iter().any(|&(fkey, _, _)| {
                let flkey = LayerTileKey::new(fkey, layer_id);
                self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).is_some_and(|(_, m)| m.scope_gen == scope_gen)
                    || peek_fallback_dynamic_slot(&self.atlas, layer_id, fkey, scope_gen, false).is_some()
                    || mgr.get_any_layer_tile(flkey).is_some_and(|c| c.rgba8.is_some())
            });
            if !any_resident_quad {
                self.fallback_cold_probes_remaining = self.fallback_cold_probes_remaining.saturating_sub(quads.len());
                if self.fallback_cold_probes_remaining == 0 {
                    break;
                }
                continue;
            }
            let target_is_populated = match target_populated {
                Some(v) => v,
                None => {
                    #[cfg(test)]
                    let mut empty_queries = 0usize;
                    let pop = !is_layer_tile_empty_fast(
                        mgr,
                        &self.atlas,
                        scope_gen,
                        LayerTileKey::new(target, layer_id),
                        #[cfg(test)]
                        &mut empty_queries,
                    );
                    #[cfg(test)]
                    {
                        self.fallback_spatial_queries = self.fallback_spatial_queries.saturating_add(empty_queries);
                    }
                    target_populated = Some(pop);
                    pop
                }
            };
            let expected = quads.len();
            let mut resolved = 0usize;
            let mut all_valid = true;
            for (fkey, rect, uv) in quads {
                let flkey = LayerTileKey::new(fkey, layer_id);
                let stat = self.atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).filter(|(_, m)| m.scope_gen == scope_gen);
                let dynm = peek_fallback_dynamic_slot(&self.atlas, layer_id, fkey, scope_gen, false);
                let stat_valid =
                    stat.is_some_and(|(_, m)| !matches!(m.origin, SlotOrigin::PartialMip { .. }) && mgr.is_layer_tile_valid_at(flkey, m.validated_seq));
                let dyn_valid = dynm.is_some_and(|(_, m)| mgr.is_layer_tile_valid_at(flkey, m.validated_seq));
                if stat_valid {
                    if child_quads.len() >= *child_quad_budget {
                        all_valid = false;
                        break;
                    }
                    if let Some((slot, _)) = self.atlas.get_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }, frame) {
                        child_quads.push((rect, uv, slot));
                        resolved += 1;
                    } else {
                        all_valid = false;
                    }
                    continue;
                }
                if dyn_valid {
                    if child_quads.len() >= *child_quad_budget {
                        all_valid = false;
                        break;
                    }
                    if let Some((slot, _)) = self.atlas.get_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: true }, frame) {
                        child_quads.push((rect, uv, slot));
                        resolved += 1;
                    } else {
                        all_valid = false;
                    }
                    continue;
                }
                if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_valid_layer_tile(flkey)
                {
                    if let Some(rgba8) = cpu.rgba8 {
                        if child_quads.len() >= *child_quad_budget {
                            all_valid = false;
                            break;
                        }
                        if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                            key: LayerTileSlotKey { layer_id, tile: fkey, dynamic: false },
                            kind: LayerSlotKind::Static,
                            origin: SlotOrigin::CpuStatic,
                            validated_seq: cpu.validated_seq,
                            scope_gen,
                            frame,
                            hidden_layers_mask: ctx.hidden_layers_mask,
                        })? {
                            self.atlas.set_pending_assets(slot, cpu.pending_assets, assets_gen);
                            uploads.push(PendingUpload { slot, rgba8 });
                            *static_uploads_used += 1;
                            child_quads.push((rect, uv, slot));
                            resolved += 1;
                        } else {
                            all_valid = false;
                        }
                    } else {
                        resolved += 1;
                    }
                    continue;
                }
                if target_is_populated && self.fallback_cold_probes_remaining > 0 {
                    self.fallback_cold_probes_remaining = self.fallback_cold_probes_remaining.saturating_sub(1);
                    #[cfg(test)]
                    let mut empty_queries = 0usize;
                    let is_empty = is_layer_tile_empty_fast(
                        mgr,
                        &self.atlas,
                        scope_gen,
                        flkey,
                        #[cfg(test)]
                        &mut empty_queries,
                    );
                    #[cfg(test)]
                    {
                        self.fallback_spatial_queries = self.fallback_spatial_queries.saturating_add(empty_queries);
                    }
                    if is_empty {
                        resolved += 1;
                        continue;
                    }
                }
                if child_quads.len() >= *child_quad_budget {
                    all_valid = false;
                    break;
                }
                if let Some((_, meta)) = best_resident_meta(stat, dynm)
                    && (backdrop_empty || (!backdrop_all_valid && meta.validated_seq > backdrop_min_seq))
                    && let Some((slot, _)) = self.atlas.get_slot(meta.key, frame)
                {
                    child_quads.push((rect, uv, slot));
                    resolved += 1;
                    all_valid = false;
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_any_layer_tile(flkey)
                    && (backdrop_empty || (!backdrop_all_valid && cpu.validated_seq > backdrop_min_seq))
                {
                    if let Some(rgba8) = cpu.rgba8 {
                        if let Some(slot) = self.allocate_slot(SlotAllocRequest {
                            key: LayerTileSlotKey { layer_id, tile: fkey, dynamic: false },
                            kind: LayerSlotKind::Static,
                            origin: SlotOrigin::CpuStatic,
                            validated_seq: cpu.validated_seq,
                            scope_gen,
                            frame,
                            hidden_layers_mask: ctx.hidden_layers_mask,
                        })? {
                            self.atlas.set_pending_assets(slot, cpu.pending_assets, assets_gen);
                            uploads.push(PendingUpload { slot, rgba8 });
                            *static_uploads_used += 1;
                            child_quads.push((rect, uv, slot));
                            resolved += 1;
                            all_valid = false;
                        } else {
                            all_valid = false;
                        }
                    } else {
                        resolved += 1;
                        all_valid = false;
                    }
                } else {
                    all_valid = false;
                }
            }
            if !child_quads.is_empty() {
                children_full = resolved == expected;
                children_all_valid = children_full && all_valid;
                *child_quad_budget = child_quad_budget.saturating_sub(child_quads.len());
                break;
            }
        }
        Ok((child_quads, children_full, children_all_valid))
    }
}

fn peek_fallback_dynamic_slot(atlas: &PerLayerTileAtlas, layer_id: u8, tile: TileKey, scope_gen: u64, allow_provisional: bool) -> Option<(u32, LayerSlotMeta)> {
    atlas.peek_slot(LayerTileSlotKey { layer_id, tile, dynamic: true }).filter(|(_, m)| {
        m.scope_gen == scope_gen
            && !atlas.is_superseded_by_empty(layer_id, tile, scope_gen, m.validated_seq)
            && (!m.provisional || (allow_provisional && !m.erase_provisional))
    })
}

fn best_resident_meta(stat: Option<(u32, LayerSlotMeta)>, dynm: Option<(u32, LayerSlotMeta)>) -> Option<(u32, LayerSlotMeta)> {
    match (stat, dynm) {
        (Some(s), Some(d)) => {
            if d.1.validated_seq >= s.1.validated_seq {
                Some(d)
            } else {
                Some(s)
            }
        }
        (Some(s), None) => Some(s),
        (None, Some(d)) => Some(d),
        (None, None) => None,
    }
}

fn is_layer_tile_empty_fast(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    scope_gen: u64,
    lkey: LayerTileKey,
    #[cfg(test)] query_count: &mut usize,
) -> bool {
    if atlas.scope_gen() == scope_gen && atlas.empty_seq(lkey.layer, lkey.tile).is_some_and(|seq| mgr.is_layer_tile_valid_at(lkey, seq)) {
        return true;
    }
    if atlas.peek_slot(LayerTileSlotKey { layer_id: lkey.layer, tile: lkey.tile, dynamic: false }).is_some_and(|(_, m)| {
        m.scope_gen == scope_gen
            && m.pending_assets == 0
            && matches!(m.origin, SlotOrigin::CpuStatic | SlotOrigin::GpuStatic | SlotOrigin::CompleteMip { .. })
            && mgr.is_layer_tile_valid_at(lkey, m.validated_seq)
    }) {
        return false;
    }
    #[cfg(test)]
    {
        *query_count = query_count.saturating_add(1);
    }
    mgr.is_layer_tile_empty(lkey)
}

fn layer_tile_fallback_seq(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    fkey: TileKey,
    scope_gen: u64,
    allow_empty_shortcut: bool,
    #[cfg(test)] query_count: &mut usize,
) -> Option<(bool, u64, bool)> {
    let flkey = LayerTileKey::new(fkey, layer_id);
    let stat = atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).filter(|(_, m)| m.scope_gen == scope_gen);
    let dynm = peek_fallback_dynamic_slot(atlas, layer_id, fkey, scope_gen, false);
    let gpu = best_resident_meta(stat, dynm)
        .map(|(_, m)| (!matches!(m.origin, SlotOrigin::PartialMip { .. }) && mgr.is_layer_tile_valid_at(flkey, m.validated_seq), m.validated_seq, true));
    let cpu = mgr.get_any_layer_tile(flkey).map(|c| (mgr.is_layer_tile_valid_at(flkey, c.validated_seq), c.validated_seq, true));
    let best = match (gpu, cpu) {
        (Some(g), Some(c)) => {
            if c.0 && !g.0 {
                Some(c)
            } else if g.0 && !c.0 {
                Some(g)
            } else if c.1 > g.1 {
                Some(c)
            } else {
                Some(g)
            }
        }
        (Some(g), None) => Some(g),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    if best.is_some_and(|(valid, _, _)| valid) {
        return best;
    }
    if allow_empty_shortcut
        && is_layer_tile_empty_fast(
            mgr,
            atlas,
            scope_gen,
            flkey,
            #[cfg(test)]
            query_count,
        )
    {
        return Some((true, mgr.layer_edit_seq(layer_id), false));
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn check_fresher_fallback_lod(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    target: TileKey,
    scope_gen: u64,
    stale_seq: u64,
    fallback_lod: u8,
    max_quads: usize,
    allow_empty_shortcut: bool,
    #[cfg(test)] query_count: &mut usize,
) -> bool {
    if !atlas.has_resident_layer_lod(scope_gen, layer_id, fallback_lod) && !mgr.has_cpu_cached_layer_lod(layer_id, fallback_lod) {
        return false;
    }
    let quads = fallback_quads(target, fallback_lod, max_quads);
    if quads.is_empty() {
        return false;
    }
    let any_resident_quad = quads.iter().any(|&(fkey, _, _)| {
        let flkey = LayerTileKey::new(fkey, layer_id);
        atlas.peek_slot(LayerTileSlotKey { layer_id, tile: fkey, dynamic: false }).is_some_and(|(_, m)| m.scope_gen == scope_gen)
            || peek_fallback_dynamic_slot(atlas, layer_id, fkey, scope_gen, false).is_some()
            || mgr.get_any_layer_tile(flkey).is_some()
    });
    if !any_resident_quad {
        return false;
    }
    let mut any_strictly_fresher = false;
    let mut any_resident = false;
    for &(fkey, _, _) in &quads {
        match layer_tile_fallback_seq(
            mgr,
            atlas,
            layer_id,
            fkey,
            scope_gen,
            allow_empty_shortcut,
            #[cfg(test)]
            query_count,
        ) {
            Some((true, seq, resident)) => {
                if resident {
                    any_resident = true;
                }
                if seq > stale_seq {
                    any_strictly_fresher = true;
                }
            }
            _ => return false,
        }
    }
    any_strictly_fresher && any_resident
}

#[allow(clippy::too_many_arguments)]
fn has_fresher_layer_fallback_inner(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    target: TileKey,
    scope_gen: u64,
    stale_seq: u64,
    include_coarse_ancestors: bool,
    #[cfg(test)] query_count: &mut usize,
) -> bool {
    let mut target_populated: Option<bool> = None;
    for step in 1u8..=4u8 {
        let Some(child_lod) = target.lod.checked_sub(step) else {
            break;
        };
        if !atlas.has_resident_layer_lod(scope_gen, layer_id, child_lod) && !mgr.has_cpu_cached_layer_lod(layer_id, child_lod) {
            continue;
        }
        let pop = match target_populated {
            Some(v) => v,
            None => {
                let v = !is_layer_tile_empty_fast(
                    mgr,
                    atlas,
                    scope_gen,
                    LayerTileKey::new(target, layer_id),
                    #[cfg(test)]
                    query_count,
                );
                target_populated = Some(v);
                v
            }
        };
        if check_fresher_fallback_lod(
            mgr,
            atlas,
            layer_id,
            target,
            scope_gen,
            stale_seq,
            child_lod,
            256,
            pop,
            #[cfg(test)]
            query_count,
        ) {
            return true;
        }
    }
    if include_coarse_ancestors {
        for step in 1u8..=4u8 {
            let Some(parent_lod) = target.lod.checked_add(step).filter(|&l| l <= MAX_TILE_LOD) else {
                break;
            };
            if check_fresher_fallback_lod(
                mgr,
                atlas,
                layer_id,
                target,
                scope_gen,
                stale_seq,
                parent_lod,
                4,
                false,
                #[cfg(test)]
                query_count,
            ) {
                return true;
            }
        }
    }
    false
}

pub(super) fn has_fresher_layer_fallback(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    target: TileKey,
    scope_gen: u64,
    stale_seq: u64,
) -> bool {
    #[cfg(test)]
    let mut ignored_queries = 0usize;
    has_fresher_layer_fallback_inner(
        mgr,
        atlas,
        layer_id,
        target,
        scope_gen,
        stale_seq,
        true,
        #[cfg(test)]
        &mut ignored_queries,
    )
}

/// Strictly-finer (`child_lod < target.lod`) freshness check used to prevent coarse ancestors
/// (`parent_lod > target.lod`, e.g. `+4` OverviewPins) from preempting a sharp same-LOD
/// non-provisional `dkey` or continuously-held stationary `skey` (`LS-02`).
pub(super) fn has_fresher_finer_layer_fallback(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    target: TileKey,
    scope_gen: u64,
    stale_seq: u64,
) -> bool {
    #[cfg(test)]
    let mut ignored_queries = 0usize;
    has_fresher_layer_fallback_inner(
        mgr,
        atlas,
        layer_id,
        target,
        scope_gen,
        stale_seq,
        false,
        #[cfg(test)]
        &mut ignored_queries,
    )
}

#[cfg(test)]
pub(super) fn has_fresher_layer_fallback_counted(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    layer_id: u8,
    target: TileKey,
    scope_gen: u64,
    stale_seq: u64,
    query_count: &mut usize,
) -> bool {
    has_fresher_layer_fallback_inner(mgr, atlas, layer_id, target, scope_gen, stale_seq, true, query_count)
}

/// Return `true` when `ancestor` is within `1..=MAX_AUTHORITATIVE_MIP_DEPTH` exact dyadic steps
/// above `target_lod` and every populated `target_lod` descendant on `layer_id` is already visible
/// or valid (resident with `pending_assets == 0`, or known-empty) in `atlas`.
pub(super) fn dyadic_ancestor_fully_covered_in_atlas(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    scope_gen: u64,
    layer_id: u8,
    ancestor: TileKey,
    target_lod: u8,
    visible_set: &BTreeSet<TileKey>,
) -> bool {
    let Some(steps) = ancestor.lod.checked_sub(target_lod) else {
        return false;
    };
    if steps == 0 || steps > MAX_AUTHORITATIVE_MIP_DEPTH {
        return false;
    }
    // PERF-08: short-circuit before walking descendants or querying the spatial index when
    // `target_lod` has zero resident slots on `layer_id` (off-screen deep-zoom frames).
    if !atlas.has_resident_layer_lod(scope_gen, layer_id, target_lod) {
        return false;
    }
    let mut cur = vec![ancestor];
    for _ in 0..steps {
        let mut next = Vec::with_capacity(cur.len().saturating_mul(4));
        for t in cur {
            let Some(kids) = t.dyadic_children() else {
                return false;
            };
            next.extend_from_slice(&kids);
        }
        cur = next;
    }
    cur.into_iter().all(|d| {
        if visible_set.contains(&d) {
            return true;
        }
        let dlkey = LayerTileKey::new(d, layer_id);
        if atlas.peek_slot(LayerTileSlotKey { layer_id, tile: d, dynamic: false }).is_some_and(|(_, m)| {
            m.scope_gen == scope_gen
                && m.pending_assets == 0
                && !matches!(m.origin, SlotOrigin::PartialMip { .. })
                && mgr.is_layer_tile_valid_at(dlkey, m.validated_seq)
        }) {
            return true;
        }
        if atlas.scope_gen() == scope_gen && atlas.empty_seq(layer_id, d).is_some_and(|seq| mgr.is_layer_tile_valid_at(dlkey, seq)) {
            return true;
        }
        mgr.is_layer_tile_empty(dlkey)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn enqueue_rapid_zoom_parents(
    mgr: &WorldTileManager,
    atlas: &PerLayerTileAtlas,
    scope_gen: u64,
    visible_layer_mask: u8,
    target_lod: u8,
    visible: &[TileKey],
    gpu_satisfied: &BTreeSet<LayerTileKey>,
    vrect: WorldRect,
    static_schedule: &mut Vec<TileKey>,
) {
    let visible_set: BTreeSet<TileKey> = visible.iter().copied().collect();
    let mut added = 0usize;
    for delta in [1u8, 2u8] {
        let Some(p_lod) = target_lod.checked_add(delta).filter(|&l| l <= MAX_TILE_LOD) else {
            continue;
        };
        let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(vrect, p_lod);
        let nx = tx1.saturating_sub(tx0).saturating_add(1);
        let ny = ty1.saturating_sub(ty0).saturating_add(1);
        if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > RAPID_ZOOM_PARENT_PREFETCH_CAP as i128 {
            continue;
        }
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                if added >= RAPID_ZOOM_PARENT_PREFETCH_CAP {
                    return;
                }
                let pkey = TileKey { lod: p_lod, tx, ty };
                let populated = mgr.tile_populated_layer_mask(pkey) & visible_layer_mask;
                if populated == 0 {
                    continue;
                }
                let needs_any = (0..LAYER_COUNT).any(|l| {
                    let bit = 1u8 << l;
                    let layer_id = l as u8;
                    let plkey = LayerTileKey::new(pkey, layer_id);
                    (populated & bit) != 0
                        && !gpu_satisfied.contains(&plkey)
                        && !mgr.is_layer_tile_ready(plkey)
                        && !dyadic_ancestor_fully_covered_in_atlas(mgr, atlas, scope_gen, layer_id, pkey, target_lod, &visible_set)
                });
                if needs_any && !static_schedule.contains(&pkey) {
                    static_schedule.push(pkey);
                    added += 1;
                }
            }
        }
    }
}

pub(super) fn is_undo_or_visibility_edit(
    world: &WorldState,
    prev_world_rev: u64,
    prev_visible_objects: usize,
    prev_total_objects: usize,
    cur_visible_objects: usize,
    cur_total_objects: usize,
) -> bool {
    if world.revision < prev_world_rev {
        return true;
    }
    if cur_visible_objects < prev_visible_objects || cur_total_objects < prev_total_objects {
        return true;
    }
    let delta = world.revision.saturating_sub(prev_world_rev);
    if delta > 0
        && delta <= 64
        && let Ok(mut events) = world.iter_events_after(prev_world_rev, delta as usize)
    {
        return events.any(|ev| matches!(ev.op.action, Edit::SetStrokeVisible { .. } | Edit::SetMediaVisible { .. } | Edit::SetPatchVisible { .. }));
    }
    false
}

pub(super) fn preregister_visible_anim_frames(
    mgr: &mut WorldTileManager,
    view: &Viewport,
    elapsed_ms: u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) -> Result<()> {
    let Some(scene) = mgr.scene().cloned() else {
        return Ok(());
    };
    let Ok(vrect) = photocraft_engine::scene::spatial::viewport_world_rect(view) else {
        return Ok(());
    };
    let mut to_register = Vec::new();
    for id in scene.query_world_rect_media(vrect) {
        if let Some(shared) = scene.world().media.get(&id)
            && shared.media.frames.len() > 1
            && let Ok((_, mf)) = shared.media.frame_at(elapsed_ms)
            && !mgr.has_media_frame(&mf.hash)
            && !to_register.iter().any(|f: &MediaFrame| f.hash == mf.hash)
        {
            to_register.push(mf.clone());
        }
    }
    for mf in to_register {
        if let Some(decoded) = resolve_media(&mf).map_err(|e| e.to_string())? {
            mgr.register_media_frame(mf.hash, decoded);
        }
    }
    Ok(())
}
