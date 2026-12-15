use super::geometry::{SlotKind, SlotMeta, TileAtlas};
use super::{PendingUpload, RAPID_ZOOM_PARENT_PREFETCH_CAP, Result, WorldGpu};
use photocraft_engine::scene::Viewport;
use photocraft_engine::scene::shared::{Edit, WorldState, media::MediaFrame};
use photocraft_engine::scene::spatial::{MAX_TILE_LOD, TileKey, WorldRect, fallback_quads, tile_bounds_for_rect};
use photocraft_engine::world_tiles::{RgbaFrame, WorldTileManager};
use std::sync::Arc;

impl WorldGpu {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_draw_fallback(
        &mut self,
        mgr: &mut WorldTileManager,
        target: TileKey,
        view: &Viewport,
        scope_gen: u64,
        layers_vis_gen: u64,
        frame: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        child_quad_budget: &mut usize,
    ) -> Result<FallbackResult> {
        let (backdrop_quads, backdrop_all_valid, backdrop_min_seq) =
            self.collect_layer_a_backdrop(mgr, target, scope_gen, layers_vis_gen, frame, uploads, static_uploads_used);
        let (child_quads, children_full, children_all_valid) = self.collect_layer_b_children(
            mgr,
            target,
            scope_gen,
            layers_vis_gen,
            frame,
            backdrop_quads.is_empty(),
            backdrop_all_valid,
            backdrop_min_seq,
            uploads,
            static_uploads_used,
            child_quad_budget,
        );

        // Emit Layer A backdrop (unless children already cover 100% of `target`), then Layer B on top.
        if !children_full {
            for (rect, uv, layer) in &backdrop_quads {
                self.quads.push_rect(*rect, *uv, *layer, view)?;
            }
        }
        for (rect, uv, layer) in &child_quads {
            self.quads.push_rect(*rect, *uv, *layer, view)?;
        }
        Ok(FallbackResult { drew_any: !backdrop_quads.is_empty() || !child_quads.is_empty(), fully_covered: backdrop_all_valid || children_all_valid })
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn collect_layer_a_backdrop(
        &mut self,
        mgr: &mut WorldTileManager,
        target: TileKey,
        scope_gen: u64,
        layers_vis_gen: u64,
        frame: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
    ) -> (Vec<(WorldRect, [f32; 4], u32)>, bool, u64) {
        let cur_seq = mgr.edit_seq();
        let assets_gen = mgr.patch_assets_gen();
        // Layer A: pick the best coarse ancestor level (`lod + 1 ..= MAX_TILE_LOD`, reaching into
        // the pinned coarse overview pyramid even on multi-octave rapid zoom-outs > +8 LODs) without
        // mutating `atlas` during candidate search, strictly ranking valid ancestors above stale
        // ones so an ancient rev-0 white tile can never mask newer artwork.
        struct BackdropCandidate {
            valid_full: bool,
            full: bool,
            all_valid: bool,
            min_seq: u64,
            lod: u8,
            quads: Vec<(TileKey, WorldRect, [f32; 4])>,
        }

        let target_rect = target.logical_rect();
        let inclusive = WorldRect {
            min_x: target_rect.min_x,
            min_y: target_rect.min_y,
            max_x: target_rect.max_x.saturating_sub(1).max(target_rect.min_x),
            max_y: target_rect.max_y.saturating_sub(1).max(target_rect.min_y),
        };
        let remaining_uploads = self.budget.max_uploads_per_frame.saturating_sub(*static_uploads_used);
        let mut best_backdrop: Option<BackdropCandidate> = None;
        for f_lod in target.lod.saturating_add(1)..=MAX_TILE_LOD {
            let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(inclusive, f_lod);
            let nx = tx1.saturating_sub(tx0).saturating_add(1);
            let ny = ty1.saturating_sub(ty0).saturating_add(1);
            if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > 4 {
                continue;
            }
            let mut any_resident = false;
            for ty in ty0..=ty1 {
                for tx in tx0..=tx1 {
                    let fkey = TileKey { lod: f_lod, tx, ty };
                    if self.atlas.peek_slot(fkey, false).is_some_and(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen)
                        || self
                            .atlas
                            .peek_slot(fkey, true)
                            .is_some_and(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen && !m.provisional)
                        || mgr.get_any_cpu_tile(fkey).is_some()
                    {
                        any_resident = true;
                        break;
                    }
                }
                if any_resident {
                    break;
                }
            }
            if !any_resident {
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
                let stat = self.atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
                let dynm = self.atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen && !m.provisional);
                let stat_valid = stat.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                let dyn_valid = dynm.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                let gpu_stale = best_resident_meta(stat, dynm);
                let cpu_any = mgr.get_any_cpu_tile(fkey);
                if stat_valid || dyn_valid {
                    resolved_count += 1;
                    min_seq = min_seq.min(cur_seq);
                } else if uploads_needed < remaining_uploads && mgr.has_valid_cpu_tile(fkey) {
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
                    uploads_needed += 1;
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
            let rank = (valid_full, full, all_valid, min_seq, std::cmp::Reverse(f_lod));
            let better = best_backdrop.as_ref().is_none_or(|b| rank > (b.valid_full, b.full, b.all_valid, b.min_seq, std::cmp::Reverse(b.lod)));
            if better {
                best_backdrop = Some(BackdropCandidate { valid_full, full, all_valid, min_seq, lod: f_lod, quads });
                if valid_full {
                    break;
                }
            }
        }

        let mut backdrop_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let mut backdrop_all_valid = false;
        let mut backdrop_min_seq = 0u64;
        if let Some(BackdropCandidate { quads, .. }) = best_backdrop {
            let expected = quads.len();
            let mut all_valid = true;
            let mut min_seq = u64::MAX;
            for (fkey, rect, uv) in quads {
                let stat = self.atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
                let dynm = self.atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen && !m.provisional);
                let gpu_stale = best_resident_meta(stat, dynm);
                let cpu_any = mgr.get_any_cpu_tile(fkey);
                if let Some((_, m)) = stat
                    && mgr.is_tile_valid_at(fkey, m.validated_seq)
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, false, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    min_seq = min_seq.min(cur_seq);
                } else if let Some((_, m)) = dynm
                    && mgr.is_tile_valid_at(fkey, m.validated_seq)
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, true, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    min_seq = min_seq.min(cur_seq);
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_valid_cpu_tile(fkey)
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::CoarseFallback, cpu.validated_seq, scope_gen, layers_vis_gen, frame)
                {
                    self.atlas.set_pending_assets(layer, cpu.pending_assets, assets_gen);
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    backdrop_quads.push((rect, uv, layer));
                    min_seq = min_seq.min(cpu.validated_seq);
                } else if let Some((_, meta)) = gpu_stale
                    && cpu_any.as_ref().is_none_or(|c| meta.validated_seq >= c.validated_seq)
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, meta.dynamic, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    all_valid = false;
                    min_seq = min_seq.min(meta.validated_seq);
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = cpu_any
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::CoarseFallback, cpu.validated_seq, scope_gen, layers_vis_gen, frame)
                {
                    self.atlas.set_pending_assets(layer, cpu.pending_assets, assets_gen);
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    backdrop_quads.push((rect, uv, layer));
                    all_valid = false;
                    min_seq = min_seq.min(cpu.validated_seq);
                } else if let Some((_, meta)) = gpu_stale
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, meta.dynamic, frame)
                {
                    backdrop_quads.push((rect, uv, layer));
                    all_valid = false;
                    min_seq = min_seq.min(meta.validated_seq);
                } else {
                    all_valid = false;
                }
            }
            let backdrop_full = backdrop_quads.len() == expected && expected > 0;
            backdrop_all_valid = backdrop_full && all_valid;
            backdrop_min_seq = if backdrop_quads.is_empty() { 0 } else { min_seq };
        }
        (backdrop_quads, backdrop_all_valid, backdrop_min_seq)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn collect_layer_b_children(
        &mut self,
        mgr: &mut WorldTileManager,
        target: TileKey,
        scope_gen: u64,
        layers_vis_gen: u64,
        frame: u64,
        backdrop_empty: bool,
        backdrop_all_valid: bool,
        backdrop_min_seq: u64,
        uploads: &mut Vec<PendingUpload>,
        static_uploads_used: &mut usize,
        child_quad_budget: &mut usize,
    ) -> (Vec<(WorldRect, [f32; 4], u32)>, bool, bool) {
        let assets_gen = mgr.patch_assets_gen();
        // Layer B: paint sharper/fresher finer children (`lod - 1 ..= lod - 4`) ON TOP of the coarse
        // backdrop, bounded by `child_quad_budget` (`<= 256` sub-quads per frame across viewport).
        let mut child_quads: Vec<(WorldRect, [f32; 4], u32)> = Vec::new();
        let mut children_full = false;
        let mut children_all_valid = false;
        if *child_quad_budget == 0 {
            return (child_quads, children_full, children_all_valid);
        }
        for step in 1u8..=4u8 {
            let Some(child_lod) = target.lod.checked_sub(step) else {
                break;
            };
            let quads = fallback_quads(target, child_lod, 256);
            if quads.is_empty() {
                continue;
            }
            let expected = quads.len();
            let mut all_valid = true;
            for (fkey, rect, uv) in quads {
                if child_quads.len() >= *child_quad_budget {
                    all_valid = false;
                    break;
                }
                let stat = self.atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
                let dynm = self.atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen && !m.provisional);
                let stat_valid = stat.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                let dyn_valid = dynm.is_some_and(|(_, m)| mgr.is_tile_valid_at(fkey, m.validated_seq));
                if stat_valid && let Some((layer, _)) = self.atlas.get_slot(fkey, false, frame) {
                    child_quads.push((rect, uv, layer));
                } else if dyn_valid && let Some((layer, _)) = self.atlas.get_slot(fkey, true, frame) {
                    child_quads.push((rect, uv, layer));
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_valid_cpu_tile(fkey)
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::Static, cpu.validated_seq, scope_gen, layers_vis_gen, frame)
                {
                    self.atlas.set_pending_assets(layer, cpu.pending_assets, assets_gen);
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    child_quads.push((rect, uv, layer));
                } else if let Some((_, meta)) = best_resident_meta(stat, dynm)
                    && (backdrop_empty || (!backdrop_all_valid && meta.validated_seq > backdrop_min_seq))
                    && let Some((layer, _)) = self.atlas.get_slot(fkey, meta.dynamic, frame)
                {
                    child_quads.push((rect, uv, layer));
                    all_valid = false;
                } else if *static_uploads_used < self.budget.max_uploads_per_frame
                    && let Some(cpu) = mgr.get_any_cpu_tile(fkey)
                    && (backdrop_empty || (!backdrop_all_valid && cpu.validated_seq > backdrop_min_seq))
                    && let Some(layer) = self.atlas.allocate(fkey, false, SlotKind::Static, cpu.validated_seq, scope_gen, layers_vis_gen, frame)
                {
                    self.atlas.set_pending_assets(layer, cpu.pending_assets, assets_gen);
                    uploads.push(PendingUpload { layer, rgba8: cpu.rgba8 });
                    *static_uploads_used += 1;
                    child_quads.push((rect, uv, layer));
                    all_valid = false;
                } else {
                    all_valid = false;
                }
            }
            if !child_quads.is_empty() {
                children_full = child_quads.len() == expected;
                children_all_valid = children_full && all_valid;
                *child_quad_budget = child_quad_budget.saturating_sub(child_quads.len());
                break;
            }
        }
        (child_quads, children_full, children_all_valid)
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct FallbackResult {
    pub(super) drew_any: bool,
    pub(super) fully_covered: bool,
}

fn best_resident_meta(stat: Option<(u32, SlotMeta)>, dynm: Option<(u32, SlotMeta)>) -> Option<(u32, SlotMeta)> {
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

fn tile_fallback_seq(mgr: &WorldTileManager, atlas: &TileAtlas, fkey: TileKey, scope_gen: u64, layers_vis_gen: u64) -> Option<(bool, u64)> {
    let stat = atlas.peek_slot(fkey, false).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen);
    let dynm = atlas.peek_slot(fkey, true).filter(|(_, m)| m.scope_gen == scope_gen && m.layers_vis_gen == layers_vis_gen && !m.provisional);
    let gpu = best_resident_meta(stat, dynm).map(|(_, m)| (mgr.is_tile_valid_at(fkey, m.validated_seq), m.validated_seq));
    let cpu = mgr.get_any_cpu_tile(fkey).map(|c| (mgr.is_tile_valid_at(fkey, c.validated_seq), c.validated_seq));
    match (gpu, cpu) {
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
    }
}

pub(super) fn has_fresher_fallback(mgr: &WorldTileManager, atlas: &TileAtlas, target: TileKey, scope_gen: u64, layers_vis_gen: u64, stale_seq: u64) -> bool {
    for step in [1u8, 2u8] {
        let Some(child_lod) = target.lod.checked_sub(step) else {
            continue;
        };
        let quads = fallback_quads(target, child_lod, 16);
        if quads.is_empty() {
            continue;
        }
        let mut any_strictly_fresher = false;
        let mut all_covered = true;
        for &(fkey, _, _) in &quads {
            match tile_fallback_seq(mgr, atlas, fkey, scope_gen, layers_vis_gen) {
                Some((valid, seq)) if valid || seq > stale_seq => {
                    if seq > stale_seq {
                        any_strictly_fresher = true;
                    }
                }
                _ => {
                    all_covered = false;
                    break;
                }
            }
        }
        if all_covered && any_strictly_fresher {
            return true;
        }
    }
    if let Some(parent_lod) = target.lod.checked_add(1).filter(|&l| l <= MAX_TILE_LOD) {
        let quads = fallback_quads(target, parent_lod, 4);
        if !quads.is_empty() {
            let mut any_strictly_fresher = false;
            let mut all_covered = true;
            for &(fkey, _, _) in &quads {
                match tile_fallback_seq(mgr, atlas, fkey, scope_gen, layers_vis_gen) {
                    Some((valid, seq)) if valid || seq > stale_seq => {
                        if seq > stale_seq {
                            any_strictly_fresher = true;
                        }
                    }
                    _ => {
                        all_covered = false;
                        break;
                    }
                }
            }
            if all_covered && any_strictly_fresher {
                return true;
            }
        }
    }
    false
}

pub(super) fn enqueue_rapid_zoom_parents(mgr: &WorldTileManager, target_lod: u8, vrect: WorldRect, static_schedule: &mut Vec<TileKey>) {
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
                if !mgr.has_valid_cpu_tile(pkey) && !static_schedule.contains(&pkey) {
                    static_schedule.push(pkey);
                    added += 1;
                }
            }
        }
    }
}

pub(super) fn visible_object_count(world: &WorldState) -> usize {
    let s = world.strokes.values().filter(|s| s.visible).count();
    let m = world.media.values().filter(|m| m.visible).count();
    let p = world.patches.values().filter(|p| p.visible).count();
    s.saturating_add(m).saturating_add(p)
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
    let delta = world.revision.saturating_sub(prev_world_rev);
    if delta > 0
        && delta <= 64
        && prev_world_rev >= world.base_revision()
        && let Ok(events) = world.events_after(prev_world_rev, delta as usize)
    {
        return events.iter().any(|ev| {
            matches!(
                ev.op.action,
                Edit::SetStrokeVisible { .. }
                    | Edit::SetMediaVisible { .. }
                    | Edit::SetPatchVisible { .. }
                    | Edit::UpdateLayer { .. }
                    | Edit::ReorderLayers { .. }
            )
        });
    }
    cur_visible_objects < prev_visible_objects || (cur_total_objects == prev_total_objects && cur_visible_objects != prev_visible_objects)
}

pub(super) fn preregister_visible_anim_frames(
    mgr: &mut WorldTileManager,
    view: &Viewport,
    elapsed_ms: u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) -> Result<()> {
    if let Some(scene) = mgr.scene().cloned()
        && let Ok(vrect) = photocraft_engine::scene::spatial::viewport_world_rect(view)
    {
        let mut frames_to_register: Vec<MediaFrame> = Vec::new();
        for id in scene.query_world_rect_media(vrect) {
            if let Some(shared) = scene.world().media.get(&id)
                && shared.media.frames.len() > 1
                && let Ok((_, mf)) = shared.media.frame_at(elapsed_ms)
                && !mgr.has_media_frame(&mf.hash)
                && !frames_to_register.iter().any(|f| f.hash == mf.hash)
            {
                frames_to_register.push(mf.clone());
            }
        }
        for mf in frames_to_register {
            if let Some(decoded) = resolve_media(&mf).map_err(|e| e.to_string())? {
                mgr.register_media_frame(mf.hash, decoded);
            }
        }
    }
    Ok(())
}
