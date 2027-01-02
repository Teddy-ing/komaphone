use super::{PhotocraftApp, Rect, Tokens, Viewport, scene};
use crate::komaphone_world_gpu::{CpuLayerQuad, CpuPresentParams, CpuSettledKey, InteractivePresentParams, LayerStackSpec, OwnedLayerOverlay};
use photocraft_engine::{
    scene::{
        shared::{
            Edit, LAYER_COUNT, PatchAssetRole, RasterPatch, SharedStroke, WorldState,
            media::{AssetHash, MediaFrame},
        },
        spatial::{TileKey, WorldRect, select_target_lod, stroke_world_rect, tile_bounds_for_rect, tile_count_for_rect, viewport_world_rect, visible_tiles},
    },
    world_blender::{AsyncWorldBlender, LiveBlendSnapshot},
    world_brush::LiveTileBrush,
    world_media::{WorldRenderer, decode_frame},
    world_tiles::{GrayFrame, LayerTileKey, RgbaFrame, SceneDirtyDelta, ScheduleViewRequest, ScopeKey, TileBudget, WorldTileManager, decode_patch_gray8_png},
};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

pub(super) const CAMERA_JUMP_THRESHOLD_PX: f64 = 100.0;
const MAX_CAMERA_JUMP_EVENTS: usize = 32;
const CAMERA_JUMP_LOG_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Debug)]
pub(super) struct CameraJumpEvent {
    pub(super) dx_px: f64,
    pub(super) dy_px: f64,
    pub(super) prev_depth: u8,
    pub(super) prev_zoom: f64,
    pub(super) cur_depth: u8,
    pub(super) cur_zoom: f64,
    pub(super) preparing: bool,
    pub(super) can_render_current: bool,
    pub(super) pending_edits: usize,
    pub(super) rendered_rev: Option<u64>,
    pub(super) hint: &'static str,
}

pub(super) fn measure_camera_jump_px(prev: &scene::Camera, cur: &scene::Camera) -> Option<[f64; 2]> {
    let prev_c = scene::coordinates::center(prev).ok()?;
    let cur_c = scene::coordinates::center(cur).ok()?;
    let unit = scene::coordinates::local_unit(cur.region.depth).ok()? as f64;
    if !unit.is_finite() || unit <= 0.0 || !cur.zoom.is_finite() || cur.zoom <= 0.0 {
        return None;
    }
    let scale = cur.zoom / unit;
    let dx = (cur_c.x.0 - prev_c.x.0) as f64 * scale;
    let dy = (cur_c.y.0 - prev_c.y.0) as f64 * scale;
    (dx.is_finite() && dy.is_finite()).then_some([dx, dy])
}

static NEXT_LIVE_BLEND_ID: AtomicU64 = AtomicU64::new(1);

pub(super) struct ActiveBlender {
    pub(super) id: u64,
    pub(super) account: photocraft_engine::worlds::Account,
    pub(super) canvas: scene::CanvasId,
    pub(super) worker: AsyncWorldBlender,
    pub(super) start_time: f64,
    pub(super) latest_preview: Option<Arc<LiveBlendSnapshot>>,
    pub(super) finish_requested: bool,
    wakeup_wired: bool,
}

impl ActiveBlender {
    pub(super) fn new(account: photocraft_engine::worlds::Account, canvas: scene::CanvasId, worker: AsyncWorldBlender, start_time: f64) -> Self {
        let id = NEXT_LIVE_BLEND_ID.fetch_add(1, Ordering::Relaxed);
        Self { id, account, canvas, worker, start_time, latest_preview: None, finish_requested: false, wakeup_wired: false }
    }

    pub(super) fn ensure_wakeup(&mut self, ctx: &egui::Context) {
        if !self.wakeup_wired {
            let wake_ctx = ctx.clone();
            self.worker.set_wakeup(Arc::new(move || wake_ctx.request_repaint()));
            self.wakeup_wired = true;
        }
    }

    pub(super) fn push_screen_point(&mut self, pt: photocraft_paint::StrokePoint) -> bool {
        self.worker.push_screen_points(&[pt])
    }

    pub(super) fn poll(&mut self) -> Option<String> {
        if let Some(snap) = self.worker.poll_latest_preview() {
            self.latest_preview = Some(snap);
        }
        self.worker.take_error()
    }

    pub(super) fn live_blend_input(&self) -> Option<crate::komaphone_world_gpu::LiveBlendInput<'_>> {
        let snap = self.latest_preview.as_deref()?;
        let total_dirty = snap.total_dirty?;
        Some(crate::komaphone_world_gpu::LiveBlendInput { blend_id: self.id, preview: snap.as_live_preview(), total_dirty, dirty_stamps: &snap.dirty_stamps })
    }
}
mod output;
mod preparation;
use output::OutputCache;
use preparation::{Key, Revision, Scope, Worker, accumulate_dirty_delta, merge_dirty_delta};

pub(super) const LIVE_TILE_BRUSH_RING_CAP: usize = 8;

#[derive(Clone, Debug)]
pub(super) struct LocalBrushDraftSpec {
    pub(super) id: scene::StrokeId,
    pub(super) layer: u8,
    pub(super) drawing: bool,
    pub(super) stroke: scene::Stroke,
}

/// Bounded LRU ring (`cap = 8`) of active + recently committed local [`LiveTileBrush`]
/// instances fenced by `scope_gen` (`SKIP24-02` / `GPU-06`, `HIC-07`).
///
/// Updates matching strokes in place via `sync_points` + `ensure_lod(target_lod)` so
/// `committed_dabs` survive rapid back-to-back strokes and pan/zoom LOD shifts without
/// rebuilding `LiveTileBrush::new` from scratch.
#[derive(Default)]
pub(super) struct LiveTileBrushRing {
    scope_gen: u64,
    /// Entries stored in LRU-to-MRU order (`entries[0]` = LRU, `entries.last()` = MRU).
    entries: Vec<(scene::StrokeId, u8, LiveTileBrush)>,
    #[cfg(test)]
    rebuild_count: usize,
}

impl LiveTileBrushRing {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn reset_scope(&mut self, scope_gen: u64) {
        self.entries.clear();
        self.scope_gen = scope_gen;
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(super) fn scope_gen(&self) -> u64 {
        self.scope_gen
    }

    pub(super) fn get(&self, id: scene::StrokeId) -> Option<&LiveTileBrush> {
        self.entries.iter().find(|(eid, _, _)| *eid == id).map(|(_, _, b)| b)
    }

    #[cfg(test)]
    pub(super) fn get_mut(&mut self, id: scene::StrokeId) -> Option<&mut LiveTileBrush> {
        self.entries.iter_mut().find(|(eid, _, _)| *eid == id).map(|(_, _, b)| b)
    }

    #[cfg(test)]
    pub(super) fn rebuild_count(&self) -> usize {
        self.rebuild_count
    }

    #[cfg(test)]
    pub(super) fn ids_lru_to_mru(&self) -> Vec<scene::StrokeId> {
        self.entries.iter().map(|(id, _, _)| *id).collect()
    }

    #[cfg(test)]
    pub(super) fn upsert(&mut self, scope_gen: u64, target_lod: u8, spec: &LocalBrushDraftSpec) -> Result<(), String> {
        self.upsert_with_mode(scope_gen, target_lod, spec, false)
    }

    pub(super) fn upsert_with_mode(&mut self, scope_gen: u64, target_lod: u8, spec: &LocalBrushDraftSpec, gpu_brush_active: bool) -> Result<(), String> {
        if self.scope_gen != scope_gen {
            self.reset_scope(scope_gen);
        }
        if let Some(pos) = self.entries.iter().position(|(id, _, _)| *id == spec.id) {
            if let Some((_, layer, live)) = self.entries.get_mut(pos) {
                *layer = spec.layer;
                live.sync_points(&spec.stroke.points, spec.stroke.samples.as_deref()).map_err(|e| e.to_string())?;
                if gpu_brush_active {
                    live.ensure_lod_gpu(target_lod);
                } else {
                    live.ensure_lod(target_lod);
                }
            }
            if let Some(tail) = self.entries.get_mut(pos..) {
                tail.rotate_left(1);
            }
            return Ok(());
        }
        let live = LiveTileBrush::new(&spec.stroke, target_lod).map_err(|e| e.to_string())?;
        while self.entries.len() >= LIVE_TILE_BRUSH_RING_CAP {
            self.entries.remove(0);
        }
        #[cfg(test)]
        {
            self.rebuild_count = self.rebuild_count.saturating_add(1);
        }
        self.entries.push((spec.id, spec.layer, live));
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn sync(&mut self, scope_gen: u64, target_lod: u8, specs: &[LocalBrushDraftSpec]) -> Result<(), String> {
        self.sync_with_mode(scope_gen, target_lod, specs, false)
    }

    pub(super) fn sync_with_mode(&mut self, scope_gen: u64, target_lod: u8, specs: &[LocalBrushDraftSpec], gpu_brush_active: bool) -> Result<(), String> {
        if self.scope_gen != scope_gen {
            self.reset_scope(scope_gen);
        }
        let mut kept: Vec<&LocalBrushDraftSpec> = Vec::with_capacity(specs.len().min(LIVE_TILE_BRUSH_RING_CAP));
        for spec in specs {
            if kept.len() >= LIVE_TILE_BRUSH_RING_CAP {
                break;
            }
            if !kept.iter().any(|existing| existing.id == spec.id) {
                kept.push(spec);
            }
        }
        self.entries.retain(|(id, _, _)| kept.iter().any(|s| s.id == *id));
        // Process lowest priority -> highest priority so `specs[0]` (active draft) lands at MRU.
        for spec in kept.iter().rev() {
            self.upsert_with_mode(scope_gen, target_lod, spec, gpu_brush_active)?;
        }
        Ok(())
    }

    pub(super) fn brushes_mut(&mut self) -> Vec<&mut LiveTileBrush> {
        self.entries.iter_mut().rev().map(|(_, _, b)| b).collect()
    }
}

#[derive(Default)]
pub struct Presentation {
    activation: u64,
    key: Option<Key>,
    ready: Option<Key>,
    worker: Option<Worker>,
    prepare_error: Option<String>,
    renderer: Option<WorldRenderer>,
    gpu: Option<Box<crate::komaphone_world_gpu::WorldGpu>>,
    health: Option<photocraft_gpu::DeviceHealth>,
    tile_manager: Option<WorldTileManager>,
    cpu_presenter: crate::komaphone_world_gpu::CpuTilePresenter,
    output: OutputCache,
    texture: Option<egui::TextureId>,
    texture_scope: Option<Scope>,
    live_tile_ring: LiveTileBrushRing,
    pub(super) live_blender: Option<Box<ActiveBlender>>,
    smoothing_string: Option<([f64; 2], [f64; 2])>,
    last_view_lod: Option<(Viewport, u8)>,
    pub(super) overlay_composited_in_canvas: bool,
    last_telemetry_camera: Option<(u64, scene::CanvasId, scene::Camera, [u32; 2], bool)>,
    camera_jump_events: VecDeque<CameraJumpEvent>,
    last_camera_jump_log: Option<web_time::Instant>,
    camera_jump_log_count: u64,
    pending_dirty: Option<SceneDirtyDelta>,
    pub render_ms: f64,
    pub preparing: bool,
    preparing_since: Option<web_time::Instant>,
    cpu_initial_hold_active: bool,
    initial_hold_since: Option<web_time::Instant>,
    pub(crate) can_render_current: bool,
    pub rendered_revision: Option<u64>,
    pub stats: crate::komaphone_world_gpu::Stats,
}

impl Presentation {
    /// Drop all GPU presenter state (releasing egui-registered textures via `WorldGpu::drop`)
    /// so subsequent frames render seamlessly through `CpuTilePresenter`.
    pub(crate) fn drop_gpu(&mut self) {
        self.gpu = None;
        self.health = None;
        if let Some(mgr) = self.tile_manager.as_mut() {
            mgr.set_gpu_brush_active(false);
            mgr.clear_gpu_tiles_inflight();
        }
        self.output.clear();
        self.texture = None;
        self.stats.gpu_pages = 0;
        self.stats.tile_array_bytes = 0;
        self.stats.gpu_brush_active = false;
        self.stats.gpu_brush_vram_bytes = 0;
    }

    pub(crate) fn clear_live_blender(&mut self) {
        if let Some(blender) = self.live_blender.take() {
            blender.worker.cancel();
        }
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.clear_live_blend_handoff();
        }
    }

    pub(super) fn tile_manager_scope_gen(&self) -> u64 {
        self.tile_manager.as_ref().map_or(0, WorldTileManager::scope_gen)
    }

    pub(super) fn rendered_scene_contains_stroke(&self, canvas: scene::CanvasId, id: scene::StrokeId) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.world().canvas == canvas && r.world().strokes.contains_key(&id))
    }

    pub(super) fn rect_tiles_valid_in_view(&self, canvas: scene::CanvasId, layer: u8, target_rect: WorldRect) -> bool {
        let (Some(mgr), Some((view, lod))) = (self.tile_manager.as_ref(), self.last_view_lod.as_ref()) else {
            return true;
        };
        if view.camera.canvas != canvas {
            return true;
        }
        let Ok(vrect) = viewport_world_rect(view) else {
            return true;
        };
        let Some(clipped) = vrect.intersection(&target_rect) else {
            return true;
        };
        if tile_count_for_rect(clipped, *lod) > 256 {
            return true;
        }
        let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(clipped, *lod);
        for ty in ty0..=ty1 {
            for tx in tx0..=tx1 {
                if !mgr.is_layer_tile_ready(LayerTileKey::new(TileKey { lod: *lod, tx, ty }, layer)) {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn stroke_tiles_rendered(&self, canvas: scene::CanvasId, id: scene::StrokeId) -> bool {
        let Some(r) = self.renderer.as_ref() else {
            return false;
        };
        if r.world().canvas != canvas {
            return false;
        }
        let Some(shared) = r.world().strokes.get(&id) else {
            return false;
        };
        if !shared.visible {
            return true;
        }
        let Ok(srect) = stroke_world_rect(&shared.stroke) else {
            return true;
        };
        self.rect_tiles_valid_in_view(canvas, shared.stroke.layer, srect)
    }

    /// Stamp a committed `PatchKind::Fill` (`paintBucket`, `Line`, or `Shape`) directly into
    /// `WorldTileManager`'s per-layer Frame-0 handoff cache so it composites on Frame 0 at
    /// `patch.layer`'s exact z-index, opacity, blend mode, and Alpha Lock without screen overlays.
    pub(super) fn apply_committed_fill_patch_handoff(&mut self, canvas: scene::CanvasId, patch: &RasterPatch, mask_png: &[u8]) {
        let (Some(mgr), Some((view, lod))) = (self.tile_manager.as_mut(), self.last_view_lod.as_ref()) else {
            return;
        };
        if view.camera.canvas != canvas {
            return;
        }
        let Ok(mask) = decode_patch_gray8_png(mask_png, patch.pixel_w, patch.pixel_h) else {
            return;
        };
        let Ok(visible) = visible_tiles(view, *lod, mgr.budget().max_visible_tiles) else {
            return;
        };
        mgr.apply_committed_fill_patch_handoff(patch, &mask, &visible);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe_camera_telemetry(
        &mut self,
        activation: u64,
        canvas: scene::CanvasId,
        view: &Viewport,
        in_review: bool,
        expected_move: bool,
        pending_edits: usize,
        hint: &'static str,
    ) {
        let dims = [view.width, view.height];
        if let Some((prev_act, prev_canvas, prev_cam, prev_dims, prev_review)) = &self.last_telemetry_camera
            && *prev_act == activation
            && *prev_canvas == canvas
            && *prev_dims == dims
            && *prev_review == in_review
            && !expected_move
            && let Some([dx_px, dy_px]) = measure_camera_jump_px(prev_cam, &view.camera)
            && (dx_px.abs() > CAMERA_JUMP_THRESHOLD_PX || dy_px.abs() > CAMERA_JUMP_THRESHOLD_PX)
        {
            while self.camera_jump_events.len() >= MAX_CAMERA_JUMP_EVENTS {
                self.camera_jump_events.pop_front();
            }
            let event = CameraJumpEvent {
                dx_px,
                dy_px,
                prev_depth: prev_cam.region.depth,
                prev_zoom: prev_cam.zoom,
                cur_depth: view.camera.region.depth,
                cur_zoom: view.camera.zoom,
                preparing: self.preparing,
                can_render_current: self.can_render_current,
                pending_edits,
                rendered_rev: self.rendered_revision,
                hint,
            };
            let now = web_time::Instant::now();
            if self.last_camera_jump_log.is_none_or(|t| now.saturating_duration_since(t) >= CAMERA_JUMP_LOG_COOLDOWN) {
                self.last_camera_jump_log = Some(now);
                self.camera_jump_log_count = self.camera_jump_log_count.saturating_add(1);
                eprintln!(
                    "komaphone unexpected camera jump: dx={:.1}px dy={:.1}px d{}@{:.3} -> d{}@{:.3} preparing={} can_render={} pending={} rev={:?} hint={} (total_logs={})",
                    event.dx_px,
                    event.dy_px,
                    event.prev_depth,
                    event.prev_zoom,
                    event.cur_depth,
                    event.cur_zoom,
                    event.preparing,
                    event.can_render_current,
                    event.pending_edits,
                    event.rendered_rev,
                    event.hint,
                    self.camera_jump_log_count
                );
            }
            self.camera_jump_events.push_back(event);
        }
        self.last_telemetry_camera = Some((activation, canvas, view.camera.clone(), dims, in_review));
    }

    pub(super) fn current_index_for(&self, display: &WorldState) -> Option<Arc<photocraft_engine::world_tiles::WorldSceneIndex>> {
        self.renderer
            .as_ref()
            .filter(|r| r.world().canvas == display.canvas && r.world().revision == display.revision && r.world().layers_revision == display.layers_revision)
            .map(|r| Arc::clone(r.index()))
    }

    pub(super) fn register_decoded_patch_frames(
        &mut self,
        rgba_hash: AssetHash,
        rgba_frame: Arc<RgbaFrame>,
        mask_hash: Option<AssetHash>,
        mask_frame: Option<Arc<GrayFrame>>,
    ) {
        if let Some(mgr) = self.tile_manager.as_mut() {
            mgr.register_decoded_patch_frames(rgba_hash, rgba_frame, mask_hash, mask_frame);
        }
    }

    pub(super) fn register_patch_asset_png(&mut self, hash: AssetHash, pixel_w: u32, pixel_h: u32, role: PatchAssetRole, png_bytes: &[u8]) {
        if let Some(mgr) = self.tile_manager.as_mut()
            && !mgr.is_decode_failed(&hash)
        {
            let _ = mgr.register_patch_png(hash, pixel_w, pixel_h, role, png_bytes);
        }
    }

    fn can_render(&self, wanted: &Key) -> bool {
        self.renderer.is_some() && self.ready.as_ref().is_some_and(|ready| ready == wanted || ready.may_show_before(wanted))
    }

    pub(crate) fn review_settled_for(&self, end: u64, position: u64) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            !self.preparing
                && !self.stats.is_refining
                && self.stats.pending_tiles == 0
                && self.stats.anim_pending_tiles == 0
                && self.ready.as_ref().is_some_and(|r| matches!(r.revision, Revision::Review { end: e, position: p } if e == end && p == position))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (end, position);
            true
        }
    }

    fn has_retained_same_scope_texture(&self) -> bool {
        self.texture.is_some() && self.texture_scope.as_ref().is_some_and(|ts| self.key.as_ref().is_some_and(|k| k.scope == *ts))
    }

    pub(crate) fn shows_preparing_overlay(&self) -> bool {
        let has_retained = self.has_retained_same_scope_texture();
        if self.cpu_initial_hold_active {
            if !has_retained {
                return true;
            }
            return self.initial_hold_since.is_some_and(|since| since.elapsed() >= std::time::Duration::from_millis(300));
        }
        if !self.preparing {
            return false;
        }
        // EW-20: never flash the "Preparing…" pill during Live drawing when a valid canvas is already renderable.
        if self.can_render_current && self.key.as_ref().is_some_and(|k| matches!(k.revision, Revision::Live { .. })) {
            return false;
        }
        // RSUP-07: apply the 300 ms grace delay whenever a valid same-scope retained texture is
        // already onscreen (matching S-02a) so fast Review <-> Live transitions never flash a pill.
        let has_visual = self.can_render_current || has_retained;
        !has_visual || self.preparing_since.is_some_and(|since| since.elapsed() >= std::time::Duration::from_millis(300))
    }

    pub(crate) fn preparing_overlay_message(&self) -> &'static str {
        if self.has_retained_same_scope_texture() && self.key.as_ref().is_some_and(|k| matches!(k.revision, Revision::Live { .. })) {
            "Returning to current canvas…"
        } else {
            "Preparing the selected canvas revision…"
        }
    }

    #[cfg(test)]
    pub(crate) fn gpu_held_review_frames(&self) -> u32 {
        self.gpu.as_deref().map_or(0, crate::komaphone_world_gpu::WorldGpu::held_review_frames)
    }

    fn accumulate_pending_dirty(&mut self, dirty: SceneDirtyDelta) {
        accumulate_dirty_delta(&mut self.pending_dirty, dirty);
    }

    fn take_merged_pending_dirty(&mut self, dirty: SceneDirtyDelta) -> SceneDirtyDelta {
        match self.pending_dirty.take() {
            None => dirty,
            Some(existing) => merge_dirty_delta(existing, dirty),
        }
    }

    fn poll_worker(&mut self, wanted: &Key) {
        while let Some(completed) = self.worker.as_ref().and_then(Worker::take) {
            if completed.key.scope != wanted.scope {
                continue;
            }
            if completed.key == *wanted || completed.key.may_show_before(wanted) {
                self.preparing = completed.key != *wanted;
                self.preparing_since = self.preparing.then(web_time::Instant::now);
                match completed.result {
                    Ok(renderer) => {
                        self.install_with_dirty(renderer, completed.key, completed.dirty);
                    }
                    Err(error) => {
                        self.prepare_error = Some(error);
                    }
                }
            } else if completed.result.is_ok() {
                // Preserve valid per-layer dirty delta on non-`may_show_before` results in the
                // same scope so the next installed frame invalidates every touched layer tile.
                self.accumulate_pending_dirty(completed.dirty);
            }
        }
    }

    fn request_if_needed(&mut self, wanted: &Key, source: impl FnOnce() -> Arc<WorldState>) -> Result<(), String> {
        if self.key.as_ref() != Some(wanted) {
            // EW-20: skip re-queueing the preparation worker on pure `canonical`/`pending` ACK bumps
            // when the rendered live `display` revision and history prefix are identical.
            let payload = if !self.preparing
                && let (Some(ready), Some(renderer)) = (self.ready.as_ref(), self.renderer.as_ref())
                && ready.scope == wanted.scope
                && let (Revision::Live { display: old_disp, pending: old_pending, .. }, Revision::Live { display: new_disp, .. }) =
                    (&ready.revision, &wanted.revision)
                && old_disp == new_disp
            {
                let candidate = source();
                if preparation::same_history_prefix(renderer.world(), &candidate, *new_disp, *old_pending) {
                    self.key = Some(wanted.clone());
                    self.ready = Some(wanted.clone());
                    self.prepare_error = None;
                    self.preparing = false;
                    self.preparing_since = None;
                    return Ok(());
                }
                candidate
            } else {
                source()
            };
            self.worker.as_ref().ok_or_else(|| "Canvas preparation worker unavailable".to_owned())?.request(wanted.clone(), payload)?;
            self.key = Some(wanted.clone());
            self.prepare_error = None;
            self.preparing = true;
            if self.preparing_since.is_none() {
                self.preparing_since = Some(web_time::Instant::now());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn install(&mut self, renderer: WorldRenderer, key: Key) {
        self.install_with_dirty(renderer, key, SceneDirtyDelta::full_all_layers());
    }

    fn install_with_dirty(&mut self, renderer: WorldRenderer, key: Key, dirty: SceneDirtyDelta) {
        // Equal revision numbers can still represent different optimistic
        // sources. Replacing a source always invalidates its completed output cache.
        self.output.clear();
        self.rendered_revision = Some(renderer.world().revision);
        let review_end = match key.revision {
            Revision::Live { .. } => None,
            Revision::Review { end, .. } => Some(end),
        };
        let scope_key = ScopeKey::new(
            key.scope.activation,
            &key.scope.account.endpoint,
            key.scope.account.profile.as_str(),
            key.scope.account.device.as_str(),
            key.scope.canvas,
            review_end,
        );
        let same_scope = self.ready.as_ref().is_some_and(|prev| {
            let prev_end = match prev.revision {
                Revision::Live { .. } => None,
                Revision::Review { end, .. } => Some(end),
            };
            prev.scope == key.scope && prev_end == review_end
        });
        let trigger_undo_barrier =
            same_scope && review_end.is_none() && self.renderer.as_ref().is_some_and(|old_r| is_live_undo_or_hide(old_r.world(), renderer.world()));
        if trigger_undo_barrier || !same_scope {
            self.live_tile_ring.clear();
        }
        if self.tile_manager.is_some() {
            if same_scope {
                let effective_dirty = self.take_merged_pending_dirty(dirty);
                if let Some(mgr) = self.tile_manager.as_mut() {
                    mgr.update_scene(Arc::clone(renderer.index()), &effective_dirty);
                }
                if trigger_undo_barrier
                    && !effective_dirty.is_empty()
                    && let Some(gpu) = self.gpu.as_mut()
                {
                    let dirty_mask = effective_dirty.rects.iter().fold(effective_dirty.full_layers, |m, r| m | r.layer_mask);
                    gpu.clear_live_blend_handoff_for_layers(dirty_mask);
                    gpu.clear_dynamic_slots_for_layers(dirty_mask);
                }
            } else {
                self.pending_dirty = None;
                if let Some(mgr) = self.tile_manager.as_mut() {
                    mgr.set_scope(scope_key, Arc::clone(renderer.index()));
                }
            }
        } else if same_scope {
            self.accumulate_pending_dirty(dirty);
        } else {
            self.pending_dirty = None;
        }
        self.renderer = Some(renderer);
        self.ready = Some(key);
    }
}

fn is_live_undo_or_hide(old: &WorldState, new: &WorldState) -> bool {
    if old.canvas != new.canvas {
        return false;
    }
    if new.revision < old.revision {
        return true;
    }
    let delta = new.revision.saturating_sub(old.revision);
    let prefix_matches = old.revision == old.base_revision()
        || (old.revision > old.base_revision() && old.event_at(old.revision).zip(new.event_at(old.revision)).is_some_and(|(a, b)| a == b));
    if prefix_matches
        && new.base_revision() == old.base_revision()
        && delta > 0
        && delta <= 64
        && let Ok(mut events) = new.iter_events_after(old.revision, delta as usize)
        && events.len() == delta as usize
    {
        return events.any(|ev| matches!(ev.op.action, Edit::SetStrokeVisible { .. } | Edit::SetMediaVisible { .. } | Edit::SetPatchVisible { .. }));
    }
    for (id, old_s) in &old.strokes {
        match new.strokes.get(id) {
            Some(new_s) if new_s.visible != old_s.visible => return true,
            None if old_s.visible => return true,
            _ => {}
        }
    }
    for (id, old_m) in &old.media {
        match new.media.get(id) {
            Some(new_m) if new_m.visible != old_m.visible => return true,
            None if old_m.visible => return true,
            _ => {}
        }
    }
    for (id, old_p) in &old.patches {
        match new.patches.get(id) {
            Some(new_p) if new_p.visible != old_p.visible => return true,
            None if old_p.visible => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn prune(app: &mut PhotocraftApp) {
    if app.world_render.activation != app.session.worlds.activation {
        let worker = app.world_render.worker.take();
        if let Some(worker) = &worker {
            worker.invalidate();
        }
        if let Some(mgr) = app.world_render.tile_manager.as_mut() {
            mgr.purge_scope();
        }
        app.ui.world.blender_active = false;
        app.world_render = Presentation { activation: app.session.worlds.activation, worker, ..Default::default() };
    }
}

/// Sample the composited visible canvas pixel at `screen` (respecting `hidden_layers` over white paper).
/// Client-only: emits zero network traffic.
pub(super) fn sample_visible_pixel(app: &mut PhotocraftApp, view: &Viewport, screen: [f64; 2], elapsed_ms: u64) -> Result<[f32; 4], String> {
    let active = app.session.worlds.active.as_ref().ok_or_else(|| "Open a shared canvas first".to_owned())?;
    let canvas = active.info.canvas;
    let display = Arc::clone(&active.display);
    let hidden_layers = active.viewer.hidden_layers;
    let world_pt = scene::coordinates::screen_to_point(view, screen).map_err(|e| e.to_string())?;
    let sample_cam = scene::coordinates::target(canvas, world_pt, view.camera.region.depth, view.camera.zoom).map_err(|e| e.to_string())?;
    let sample_view = Viewport { camera: sample_cam, width: 1, height: 1 };

    let mut resolve = |frame: &MediaFrame| -> photocraft_engine::Result<Vec<u8>> {
        if let Some(bytes) = app.session.worlds.assets.bytes(frame)? {
            return Ok((*bytes).clone());
        }
        if let Some(bytes) = app.session.world_cached_patch_blob(canvas, frame.hash) {
            return Ok((*bytes).clone());
        }
        Err(photocraft_engine::EngineError::Other("Media asset not yet loaded".into()))
    };

    let reuse =
        app.world_render.renderer.as_ref().is_some_and(|r| {
            r.world().canvas == display.canvas && r.world().revision == display.revision && r.world().layers_revision == display.layers_revision
        });
    let rgba = if reuse && let Some(renderer) = app.world_render.renderer.as_mut() {
        renderer.render_capture_rgba(&sample_view, elapsed_ms, !hidden_layers, true, true, &mut resolve).map_err(|e| e.to_string())?
    } else if let Some(prepared) = app.session.worlds.prepared_index_for(&display) {
        let mut renderer = WorldRenderer::from_index(prepared);
        renderer.render_capture_rgba(&sample_view, elapsed_ms, !hidden_layers, true, true, &mut resolve).map_err(|e| e.to_string())?
    } else {
        let mut renderer = WorldRenderer::new(&display).map_err(|e| e.to_string())?;
        let rgba = renderer.render_capture_rgba(&sample_view, elapsed_ms, !hidden_layers, true, true, &mut resolve).map_err(|e| e.to_string())?;
        app.session.worlds.set_prepared_index(Arc::clone(renderer.index()));
        rgba
    };
    let r = f32::from(rgba.first().copied().unwrap_or(255)) / 255.0;
    let g = f32::from(rgba.get(1).copied().unwrap_or(255)) / 255.0;
    let b = f32::from(rgba.get(2).copied().unwrap_or(255)) / 255.0;
    Ok([r, g, b, 1.0])
}

pub(super) fn paint(app: &mut PhotocraftApp, ui: &egui::Ui, rect: Rect, view: &Viewport, camera_changed_by_input: bool) {
    prune(app);
    let mut presentation = std::mem::take(&mut app.world_render);
    let (in_review, pending_edits) =
        app.session.worlds.active.as_ref().map_or((false, 0), |a| (a.viewer.review.as_ref().is_some_and(|r| r.interval.is_some()), a.pending));
    let expected_move =
        camera_changed_by_input || app.ui.world.pan.is_some() || app.session.worlds.flight.is_some() || app.session.worlds.tour_playback.is_some();
    presentation.observe_camera_telemetry(app.session.worlds.activation, view.camera.canvas, view, in_review, expected_move, pending_edits, "render::paint");
    let start = web_time::Instant::now();
    presentation.overlay_composited_in_canvas = false;
    let result = paint_inner(app, ui, rect, view, &mut presentation);
    presentation.render_ms = start.elapsed().as_secs_f64() * 1000.0;
    let tokens = Tokens::get(ui.ctx());
    let painter = ui.painter_at(rect);
    let has_texture = match &result {
        Ok(Some(_)) => true,
        Ok(None) => presentation.texture.is_some(),
        Err(_) => presentation.can_render_current && presentation.texture.is_some(),
    };
    let backdrop = if has_texture { egui::Color32::WHITE } else { tokens.canvas };
    painter.rect_filled(rect, 0.0, backdrop);
    match result {
        Ok(Some(texture)) => {
            presentation.texture = Some(texture);
            painter.image(texture, rect, Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
        }
        Ok(None) => {
            presentation.overlay_composited_in_canvas = false;
            // S-02a: keep painting the retained same-scope texture instead of flashing blank white
            // while Live <-> Review or history backfill prepares.
            if let Some(texture) = presentation.texture {
                painter.image(texture, rect, Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
            }
        }
        Err(error) => {
            presentation.overlay_composited_in_canvas = false;
            app.ui.world.message = Some(error);
            if presentation.can_render_current
                && let Some(texture) = presentation.texture
            {
                painter.image(texture, rect, Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
            }
        }
    }
    paint_overlays(app, ui, &painter, rect, view, &mut presentation);
    app.world_render = presentation;
}

fn paint_overlays(app: &mut PhotocraftApp, ui: &egui::Ui, painter: &egui::Painter, rect: Rect, view: &Viewport, presentation: &mut Presentation) {
    let tokens = Tokens::get(ui.ctx());
    if let Some(active) = app.session.worlds.active.as_ref()
        && active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some())
        && let Some(stroke) = app.ui.world.highlights.stroke.and_then(|id| active.canonical.strokes.get(&id))
        && let Ok(Some(projected)) = scene::render::project(&stroke.stroke, view)
    {
        for path in projected.paths {
            let points = path.into_iter().map(|[x, y]| rect.min + egui::vec2(x, y)).collect::<Vec<_>>();
            painter.add(egui::Shape::line(points, egui::Stroke::new(2.0, tokens.accent)));
        }
    }
    if let Some(active) = app.session.worlds.active.as_ref()
        && active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some())
        && let Some(shared) = app.ui.world.highlights.media.and_then(|id| active.canonical.media.get(&id))
    {
        let media = &shared.media;
        let corner = |local| scene::coordinates::point(&media.anchor, local).and_then(|point| scene::coordinates::point_to_screen(view, point));
        if let (Ok(min), Ok(max)) = (corner(media.offset), corner([media.offset[0] + media.width, media.offset[1] + media.height])) {
            let position = |[x, y]: [f64; 2]| rect.min + egui::vec2(x.clamp(-1_000_000., 1_000_000.) as f32, y.clamp(-1_000_000., 1_000_000.) as f32);
            painter.rect_stroke(Rect::from_min_max(position(min), position(max)), 0.0, egui::Stroke::new(2.0, tokens.accent), egui::StrokeKind::Middle);
        }
    }
    super::collaborators::paint_peer_overlays(app, ui, painter, rect, view);
    if let Some(([bx, by], [px, py])) = presentation.smoothing_string {
        let a = rect.min + egui::vec2(bx as f32, by as f32);
        let b = rect.min + egui::vec2(px as f32, py as f32);
        if a.distance(b) >= 2.0 {
            painter.line_segment([a, b], egui::Stroke::new(3.0, egui::Color32::from_black_alpha(110)));
            painter.line_segment([a, b], egui::Stroke::new(1.0, egui::Color32::WHITE));
            painter.circle_filled(a, 2.5, egui::Color32::WHITE);
        }
    }
    let show_preparing = presentation.shows_preparing_overlay();
    if show_preparing || presentation.stats.pending_assets > 0 {
        let message = if show_preparing { presentation.preparing_overlay_message() } else { "Loading shared media…" };
        let backing = paint_status_overlay_pill(painter, rect, &tokens, message);
        app.world_probe.obscured(backing);
    }
    if let Some((msg, pos, started)) = app.ui.world.cursor_toast.as_ref().cloned() {
        if started.elapsed() < std::time::Duration::from_millis(2200) {
            let galley = painter.layout_no_wrap(msg, egui::FontId::proportional(12.5), tokens.text);
            let pad = 6.0;
            let mut at = pos + egui::vec2(12.0, -galley.size().y - 12.0);
            let min_x = rect.left() + pad;
            let max_x = (rect.right() - pad - galley.size().x).max(min_x);
            let min_y = rect.top() + pad;
            let max_y = (rect.bottom() - pad - galley.size().y).max(min_y);
            at.x = at.x.clamp(min_x, max_x);
            at.y = at.y.clamp(min_y, max_y);
            let backing = Rect::from_min_size(at, galley.size()).expand2(egui::vec2(7.0, 4.0));
            painter.rect_filled(backing, 4.0, tokens.card);
            painter.rect_stroke(backing, 4.0, egui::Stroke::new(1.0, tokens.card_border), egui::StrokeKind::Inside);
            painter.galley(at, galley, tokens.text);
            let remaining = std::time::Duration::from_millis(2200).saturating_sub(started.elapsed());
            ui.ctx().request_repaint_after(remaining.max(std::time::Duration::from_millis(16)));
        } else {
            app.ui.world.cursor_toast = None;
        }
    }
}

/// Paints a high-contrast pill backdrop (`tokens.card` + `tokens.card_border`) for status overlays
/// on the shared canvas so light/dark canvas art never washes out the message.
pub(crate) fn paint_status_overlay_pill(painter: &egui::Painter, rect: Rect, tokens: &Tokens, message: &str) -> Rect {
    let galley = painter.layout_no_wrap(message.to_owned(), egui::FontId::proportional(13.0), tokens.text);
    let at = rect.min + egui::vec2(14.0, 14.0);
    let backing = Rect::from_min_size(at, galley.size()).expand2(egui::vec2(8.0, 4.0));
    painter.rect_filled(backing, 4.0, tokens.card);
    painter.rect_stroke(backing, 4.0, egui::Stroke::new(1.0, tokens.card_border), egui::StrokeKind::Inside);
    painter.galley(at, galley, tokens.text);
    backing
}

fn reset_scope_presentation(blender_active: &mut bool, p: &mut Presentation) {
    if let Some(worker) = &p.worker {
        worker.invalidate();
    }
    if let Some(mgr) = p.tile_manager.as_mut() {
        mgr.purge_scope();
    }
    if let Some(gpu) = p.gpu.as_mut() {
        gpu.purge_slots();
    }
    p.cpu_presenter.reset();
    p.renderer = None;
    p.output.clear();
    p.texture = None;
    p.texture_scope = None;
    p.live_tile_ring.clear();
    p.live_blender = None;
    *blender_active = false;
    p.smoothing_string = None;
    p.last_view_lod = None;
    p.overlay_composited_in_canvas = false;
    p.last_telemetry_camera = None;
    p.camera_jump_events.clear();
    p.last_camera_jump_log = None;
    p.ready = None;
    p.rendered_revision = None;
    p.preparing_since = None;
    p.cpu_initial_hold_active = false;
    p.initial_hold_since = None;
    p.can_render_current = false;
    p.pending_dirty = None;
    p.stats = Default::default();
}

fn ensure_gpu_initialized(app: &mut PhotocraftApp, p: &mut Presentation) -> Result<(), String> {
    if p.gpu.is_none()
        && app.gpu_fault.is_none()
        && let Some(rs) = app.gpu_render_state.clone()
    {
        let health = app
            .window_device
            .as_ref()
            .map(|(_, health)| health.clone())
            .or_else(|| app.gpu_health())
            .ok_or_else(|| "The shared canvas GPU is unavailable".to_owned())?;
        if let Some(fault) = health.fault() {
            p.drop_gpu();
            crate::gpu_status::fall_back_world(app, &fault);
            return Ok(());
        }
        p.output.clear();
        match crate::komaphone_world_gpu::WorldGpu::new(&rs, health.clone()) {
            Ok(gpu) => {
                p.gpu = Some(Box::new(gpu));
                p.health = Some(health);
            }
            Err(err) => {
                if let Some(fault) = health.fault() {
                    p.drop_gpu();
                    crate::gpu_status::fall_back_world(app, &fault);
                    return Ok(());
                }
                return Err(err);
            }
        }
    }
    Ok(())
}

fn ensure_worker_wakeup(p: &mut Presentation, ctx: &egui::Context) -> Result<(), String> {
    if p.worker.is_none() {
        let wake_ctx = ctx.clone();
        p.worker = Some(Worker::start_with_wakeup(Arc::new(move || wake_ctx.request_repaint()))?);
    } else if let Some(worker) = p.worker.as_ref()
        && !worker.has_wakeup()
    {
        let wake_ctx = ctx.clone();
        worker.set_wakeup(Arc::new(move || wake_ctx.request_repaint()));
    }
    Ok(())
}

fn schedule_review_preparing_deadline(p: &Presentation, ctx: &egui::Context, key: &Key) {
    let needs_grace_timer = p.preparing
        && ((p.can_render_current && matches!(key.revision, Revision::Review { .. })) || (!p.can_render_current && p.has_retained_same_scope_texture()));
    if needs_grace_timer
        && let Some(since) = p.preparing_since
        && let Some(remaining) = std::time::Duration::from_millis(300).checked_sub(since.elapsed())
        && !remaining.is_zero()
    {
        ctx.request_repaint_after(remaining);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefiningRepaint {
    None,
    Immediate,
    After(std::time::Duration),
}

fn min_opt_duration(a: Option<std::time::Duration>, b: Option<std::time::Duration>) -> Option<std::time::Duration> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Decide the repaint action after a world presentation frame (`EW24-04`).
///
/// On native (`not(wasm32)`), `WorldTileManager::set_wakeup` wakes the UI directly whenever
/// background workers complete tiles, so we only request an immediate repaint when per-frame GPU
/// upload/mip budgets were saturated (or overview uploads remain queued), schedule a bounded timer
/// for active hold/retry/animation deadlines, and otherwise sleep cleanly.
/// On `wasm32`, tiles compose synchronously 2 per frame without worker threads, so refining keeps
/// requesting immediate repaints.
fn decide_refining_repaint(
    is_refining: bool,
    anim_pending_tiles: usize,
    animated: bool,
    gpu_budget_throttled: bool,
    hold_or_retry_deadline: Option<std::time::Duration>,
) -> RefiningRepaint {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (gpu_budget_throttled, hold_or_retry_deadline);
        if is_refining || anim_pending_tiles > 0 {
            RefiningRepaint::Immediate
        } else if animated {
            RefiningRepaint::After(std::time::Duration::from_millis(16))
        } else {
            RefiningRepaint::None
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if gpu_budget_throttled {
            return RefiningRepaint::Immediate;
        }
        let anim_timer = animated.then_some(std::time::Duration::from_millis(16));
        let deadline = if is_refining || anim_pending_tiles > 0 { min_opt_duration(hold_or_retry_deadline, anim_timer) } else { anim_timer };
        match deadline {
            Some(dur) => RefiningRepaint::After(dur),
            None => RefiningRepaint::None,
        }
    }
}

fn paint_inner(app: &mut PhotocraftApp, ui: &egui::Ui, rect: Rect, view: &Viewport, p: &mut Presentation) -> Result<Option<egui::TextureId>, String> {
    let active = app.session.worlds.active.as_ref().ok_or_else(|| "Open a shared canvas".to_owned())?;
    let active_canvas_id = active.info.canvas;
    let active_hidden_layers = active.viewer.hidden_layers;
    let account = app.session.worlds.active_account().cloned().ok_or_else(|| "Connect to this canvas's account".to_owned())?;
    let interval = active.viewer.review.as_ref().and_then(|r| r.interval.as_ref());
    let cursor = interval.map(|interval| interval.position);
    let review_end = interval.map(|interval| interval.end_inclusive);
    let revision = interval.map_or_else(
        || Revision::Live { canonical: active.canonical.revision, display: active.display.revision, pending: active.pending },
        |interval| Revision::Review { end: interval.end_inclusive, position: interval.position },
    );
    let key = Key { scope: Scope { activation: app.session.worlds.activation, account, canvas: active_canvas_id }, revision };

    if p.key.as_ref().is_some_and(|previous| previous.scope != key.scope) || p.texture_scope.as_ref().is_some_and(|prev| *prev != key.scope) {
        reset_scope_presentation(&mut app.ui.world.blender_active, p);
    }
    ensure_worker_wakeup(p, ui.ctx())?;
    if cursor.is_some() && !active.canonical.has_full_history() && interval.is_some_and(|iv| iv.total_revisions() > 0) {
        // Wait for `world_ensure_full_history` to load/backfill events `1..=base_revision` instead
        // of queuing a `replay_to` job that would fail with a checkpoint error.
        // Completion wakes the UI through `WorldWorker`'s wakeup callback.
        p.prepare_error = None;
        return Ok(None);
    }
    let source_world = if cursor.is_some() { Arc::clone(&active.canonical) } else { Arc::clone(&active.display) };
    // Always drain completed worker results BEFORE computing/issuing the next request so
    // unconsumed dirty rects are merged and absorbed in order.
    p.poll_worker(&key);
    app.session.worlds.prune_rendered_peer_previews(|c, id| p.rendered_scene_contains_stroke(c, id));
    p.request_if_needed(&key, || Arc::clone(&source_world))?;
    if let Some(error) = &p.prepare_error {
        return Err(error.clone());
    }
    p.can_render_current = p.can_render(&key);
    // `Presentation::worker` wakes the UI directly on completion; arm only a single finite
    // deadline when in Review mode so the 300 ms "Preparing…" pill appears if preparation runs long.
    schedule_review_preparing_deadline(p, ui.ctx(), &key);
    if !p.can_render_current {
        return Ok(None);
    }

    // Lazily initialize GPU presenter when `gpu_render_state` is present and healthy;
    // otherwise drop GPU state cleanly and render through the per-layer CPU tile fallback.
    ensure_gpu_initialized(app, p)?;
    if let Some(fault) = p.health.as_ref().and_then(photocraft_gpu::DeviceHealth::fault) {
        p.drop_gpu();
        crate::gpu_status::fall_back_world(app, &fault);
    }

    let budget = p.gpu.as_ref().map_or_else(TileBudget::conservative, |g| g.budget());
    if p.tile_manager.is_none() {
        let mut mgr = WorldTileManager::new(budget, app.services.komaphone_tile_cache_dir.clone());
        let wake_ctx = ui.ctx().clone();
        mgr.set_wakeup(Arc::new(move || wake_ctx.request_repaint()));
        if let (Some(ready), Some(renderer)) = (p.ready.as_ref(), p.renderer.as_ref()) {
            let r_end = match ready.revision {
                Revision::Live { .. } => None,
                Revision::Review { end, .. } => Some(end),
            };
            let sk = ScopeKey::new(
                ready.scope.activation,
                &ready.scope.account.endpoint,
                ready.scope.account.profile.as_str(),
                ready.scope.account.device.as_str(),
                ready.scope.canvas,
                r_end,
            );
            mgr.set_scope(sk, Arc::clone(renderer.index()));
        }
        p.pending_dirty = None;
        p.tile_manager = Some(mgr);
    }

    let renderer = p.renderer.as_mut().ok_or_else(|| "Canvas renderer unavailable".to_owned())?;
    app.session.worlds.set_prepared_index(Arc::clone(renderer.index()));
    let elapsed_ms = ui.input(|input| (input.time.max(0.0) * 1000.0) as u64);
    let (frames, animated) = renderer.media_frames(view, elapsed_ms).map_err(|e| e.to_string())?;
    for frame in &frames {
        if let Err(error) = app.session.world_media_bytes(frame) {
            app.ui.world.message = Some(error.to_string());
            continue;
        }
        if let Some(mgr) = p.tile_manager.as_mut()
            && !mgr.has_media_frame(&frame.hash)
            && !mgr.is_decode_failed(&frame.hash)
            && let Ok(Some(bytes)) = app.session.worlds.assets.bytes(frame)
        {
            match decode_frame(frame, &bytes) {
                Ok(decoded) => mgr.register_media_frame(frame.hash, Arc::new(RgbaFrame::from(decoded))),
                Err(err) => mgr.record_decode_failure(frame.hash, "media frame", &err.to_string()),
            }
        }
    }

    let rendered_world = p.renderer.as_ref().map(WorldRenderer::world);
    let (previews, local_brush_drafts) = collect_previews(app, view, cursor.is_some(), rendered_world);
    let density = ui.ctx().pixels_per_point();
    let target_lod = match p.gpu.as_ref() {
        Some(gpu) => gpu.target_lod(view, density)?,
        None => select_target_lod(view, density, budget.max_visible_tiles, p.cpu_presenter.last_lod()).map_err(|e| e.to_string())?,
    };
    p.last_view_lod = Some((view.clone(), target_lod));

    let (stack, active_layer, active_overlay) = build_layer_stack_and_overlay(app, ui, view, p, active_canvas_id, active_hidden_layers, cursor, density);
    let scope_gen = p.tile_manager_scope_gen();
    sync_local_brush_ring(p, view, scope_gen, target_lod, &local_brush_drafts)?;

    // Guided tour playback lookahead prefetch (`t + 250 ms`).
    let lookahead_view = tour_lookahead_viewport(app, view);

    let mgr = p.tile_manager.as_mut().ok_or_else(|| "Canvas tile manager unavailable".to_owned())?;
    let effective_hidden_layers = if cursor.is_some() { 0 } else { active_hidden_layers };
    mgr.set_hidden_layers(effective_hidden_layers);

    // Hydrate cached patch blobs and request missing remote patch blobs in the visible viewport.
    if let Ok(vrect) = scene::spatial::viewport_world_rect(view) {
        let missing_patches = mgr.missing_patch_assets_in_rect(vrect);
        for (hash, _byte_len, pw, ph, role) in missing_patches {
            if let Some(bytes) = app.session.world_cached_patch_blob(active_canvas_id, hash) {
                let _ = mgr.register_patch_png(hash, pw, ph, role, &bytes);
            } else {
                let _ = app.session.world_request_patch_blob(active_canvas_id, hash);
            }
        }
    }

    if let Some(blender) = p.live_blender.as_deref_mut() {
        blender.ensure_wakeup(ui.ctx());
        if let Some(err) = blender.poll() {
            app.ui.world.message = Some(err);
        }
    }
    let retain_stale_for_review = review_end.is_some();
    let live_blend_input = if cursor.is_none()
        && let Some(blender) = p.live_blender.as_deref()
        && app.session.worlds.active_account() == Some(&blender.account)
        && blender.canvas == view.camera.canvas
    {
        blender.live_blend_input()
    } else {
        None
    };

    let overlay_ref = active_overlay.as_ref().map(OwnedLayerOverlay::as_input);
    let mut mid_frame_fault: Option<photocraft_gpu::Fault> = None;
    let gpu_texture = if let Some(gpu) = p.gpu.as_mut() {
        let mut resolve_media = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> {
            let Some(bytes) = app.session.worlds.assets.bytes(frame)? else {
                return Ok(None);
            };
            match decode_frame(frame, &bytes) {
                Ok(decoded) => Ok(Some(Arc::new(RgbaFrame::from(decoded)))),
                Err(_) => Ok(None),
            }
        };
        let mut ring_brushes = p.live_tile_ring.brushes_mut();
        match gpu.present_interactive_layers_with_ring(
            mgr,
            InteractivePresentParams {
                view,
                density,
                elapsed_ms,
                stack: &stack,
                active_layer,
                previews: &previews,
                live_tile_brush: None,
                live_blend: live_blend_input,
                overlay: overlay_ref,
                retain_stale_for_review,
            },
            &mut ring_brushes,
            &mut resolve_media,
        ) {
            Ok(tex) => {
                p.stats = gpu.stats.clone();
                if gpu.is_holding_cold_open() {
                    p.cpu_initial_hold_active = true;
                    p.initial_hold_since.get_or_insert_with(web_time::Instant::now);
                    let gpu_budget_throttled = gpu.has_throttled_gpu_work();
                    let hold_or_retry_deadline = min_opt_duration(gpu.initial_hold_remaining(), mgr.next_retry_backoff_remaining());
                    drain_and_surface_failed_tiles(app, mgr);
                    match decide_refining_repaint(p.stats.is_refining, p.stats.anim_pending_tiles, animated, gpu_budget_throttled, hold_or_retry_deadline) {
                        RefiningRepaint::Immediate => ui.ctx().request_repaint(),
                        RefiningRepaint::After(dur) => ui.ctx().request_repaint_after(dur),
                        RefiningRepaint::None => {}
                    }
                    return Ok(None);
                }
                Some(tex)
            }
            Err(err) => {
                if let Some(fault) = p.health.as_ref().and_then(photocraft_gpu::DeviceHealth::fault) {
                    mid_frame_fault = Some(fault);
                    None
                } else {
                    return Err(err);
                }
            }
        }
    } else {
        None
    };
    let texture = if let Some(tex) = gpu_texture {
        p.cpu_initial_hold_active = false;
        p.initial_hold_since = None;
        tex
    } else {
        if let Some(fault) = mid_frame_fault {
            if let Some(gpu) = p.gpu.as_mut() {
                gpu.on_device_fault(mgr);
            }
            mgr.set_gpu_brush_active(false);
            mgr.clear_gpu_tiles_inflight();
            p.gpu = None;
            p.health = None;
            p.output.clear();
            p.texture = None;
            crate::gpu_status::fall_back_world(app, &fault);
        }
        let mut resolve_media = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> {
            let Some(bytes) = app.session.worlds.assets.bytes(frame)? else {
                return Ok(None);
            };
            match decode_frame(frame, &bytes) {
                Ok(decoded) => Ok(Some(Arc::new(RgbaFrame::from(decoded)))),
                Err(_) => Ok(None),
            }
        };
        let mut ring_brushes = p.live_tile_ring.brushes_mut();
        match present_cpu_fallback_with_ring(
            ui.ctx(),
            &mut p.cpu_presenter,
            mgr,
            view,
            density,
            elapsed_ms,
            &stack,
            active_layer,
            &previews,
            &mut ring_brushes,
            live_blend_input,
            overlay_ref,
            &mut resolve_media,
            retain_stale_for_review,
            &mut p.stats,
        )? {
            Some(tex) => {
                p.cpu_initial_hold_active = false;
                p.initial_hold_since = None;
                tex
            }
            None => {
                p.cpu_initial_hold_active = true;
                p.initial_hold_since.get_or_insert_with(web_time::Instant::now);
                #[cfg(target_arch = "wasm32")]
                ui.ctx().request_repaint();
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(deadline) = min_opt_duration(p.cpu_presenter.initial_hold_remaining(), mgr.next_retry_backoff_remaining()) {
                    ui.ctx().request_repaint_after(deadline);
                }
                return Ok(None);
            }
        }
    };
    p.overlay_composited_in_canvas = active_overlay.is_some();

    if let Some(la_view) = lookahead_view
        && !p.stats.is_refining
        && let Ok(la_lod) = select_target_lod(&la_view, density, budget.max_visible_tiles, None)
        && let Ok(la_tiles) = visible_tiles(&la_view, la_lod, budget.max_visible_tiles)
    {
        let empty_satisfied = BTreeSet::new();
        let empty_stale = BTreeSet::new();
        mgr.schedule_view_layers(&ScheduleViewRequest {
            view: &la_view,
            target_lod: la_lod,
            visible_tiles: &la_tiles,
            visible_layer_mask: stack.visible_mask(),
            active_layer,
            missing_no_fallback: &[],
            stale_same_lod: &empty_stale,
            gpu_satisfied: &empty_satisfied,
            allow_prefetch: true,
        });
    }

    drain_and_surface_failed_tiles(app, mgr);

    // Ordinary live browsing may show temporary fallback while tiles settle.
    // Pixel evidence binds ONLY the exact pinned scene once all target & animated tiles have settled.
    // Background `MAP_READ` readbacks warming `cpu_cache`/`.ktile` after `SlotOrigin::GpuStatic`
    // is already crisp on screen must not block `world_probe::rendered()`.
    let gpu_only_readback_warming =
        p.stats.pending_tiles == 0 && p.stats.fallback_tiles == 0 && p.gpu.as_ref().is_some_and(|g| !g.is_holding_cold_open() && g.has_pending_gpu_readbacks());
    if p.ready.as_ref() == Some(&key) && (!p.stats.is_refining || gpu_only_readback_warming) && p.stats.anim_pending_tiles == 0 {
        crate::world_probe::rendered(app, ui, rect, view, &previews);
    }
    let gpu_budget_throttled = p.gpu.as_ref().is_some_and(|gpu| gpu.has_throttled_gpu_work());
    let cpu_hold_deadline = min_opt_duration(
        p.cpu_presenter.review_hold_remaining(),
        p.cpu_presenter.is_holding_post_scope().then(|| p.cpu_presenter.initial_hold_remaining()).flatten(),
    );
    let hold_deadline = min_opt_duration(p.gpu.as_ref().and_then(|gpu| gpu.review_hold_remaining()), cpu_hold_deadline);
    let hold_or_retry_deadline = min_opt_duration(hold_deadline, mgr.next_retry_backoff_remaining());
    match decide_refining_repaint(p.stats.is_refining, p.stats.anim_pending_tiles, animated, gpu_budget_throttled, hold_or_retry_deadline) {
        RefiningRepaint::Immediate => ui.ctx().request_repaint(),
        RefiningRepaint::After(dur) => ui.ctx().request_repaint_after(dur),
        RefiningRepaint::None => {}
    }
    p.texture_scope = Some(key.scope);
    Ok(Some(texture))
}

fn drain_and_surface_failed_tiles(app: &mut PhotocraftApp, mgr: &mut WorldTileManager) {
    let failed_tiles = mgr.drain_failed_tiles();
    let Some((first_key, first_seq, first_err)) = failed_tiles.first() else {
        return;
    };
    let count = failed_tiles.len();
    eprintln!("komaphone tile compose exhausted ({count} tile(s), first={first_key:?}, seq={first_seq}): {first_err}");
    if !app.ui.world.unfinished() {
        app.ui.world.message = Some(if count == 1 {
            format!("One canvas tile could not be rendered after retries: {first_err}")
        } else {
            format!("{count} canvas tiles could not be rendered after retries (first: {first_err})")
        });
    }
}

pub(super) fn collect_previews(
    app: &PhotocraftApp,
    view: &Viewport,
    in_review: bool,
    rendered_world: Option<&WorldState>,
) -> (Vec<SharedStroke>, Vec<LocalBrushDraftSpec>) {
    let mut previews = Vec::new();
    let mut local_brush_drafts = Vec::new();
    if in_review {
        return (previews, local_brush_drafts);
    }
    let is_rendered = |id: &scene::StrokeId| rendered_world.is_some_and(|w| w.canvas == view.camera.canvas && w.strokes.contains_key(id));
    let local_draft_id = app
        .ui
        .world
        .draft
        .as_ref()
        .filter(|d| app.session.worlds.active_account() == Some(&d.account) && d.stroke.viewport.camera.canvas == view.camera.canvas)
        .map(|d| d.id);
    let mut seen_ids = std::collections::BTreeSet::new();
    for peer in &app.session.worlds.peers {
        if peer.camera.canvas != view.camera.canvas || app.session.worlds.active_account().is_some_and(|a| a.device == peer.device) {
            continue;
        }
        if let Some(style) = &peer.stroke
            && !peer.preview.is_empty()
            && local_draft_id != Some(style.id)
            && !is_rendered(&style.id)
            && seen_ids.insert(style.id)
        {
            previews.push(SharedStroke {
                stroke: scene::Stroke {
                    id: style.id,
                    canvas: view.camera.canvas,
                    owner: peer.profile,
                    revision: 0,
                    anchor: style.anchor,
                    points: peer.preview.clone(),
                    width: style.width,
                    color: style.color,
                    erase: style.erase,
                    brush: style.brush.clone(),
                    samples: style.samples.clone(),
                    layer: style.layer,
                    preserve_alpha: style.preserve_alpha,
                },
                device: peer.device,
                provenance: None,
                visible: true,
                created_revision: 0,
                changed_revision: 0,
            });
        }
    }
    let now = web_time::Instant::now();
    for ((canvas, device, stroke_id), retained) in &app.session.worlds.retained_peer_previews {
        if *canvas != view.camera.canvas
            || app.session.worlds.active_account().is_some_and(|a| a.device == *device)
            || now.saturating_duration_since(retained.last_seen) >= std::time::Duration::from_secs(5)
            || local_draft_id == Some(*stroke_id)
            || is_rendered(stroke_id)
            || !seen_ids.insert(*stroke_id)
        {
            continue;
        }
        previews.push(retained.stroke.clone());
    }
    // Assign strictly monotonic `created_revision` above `rendered_world.revision + 1` in
    // chronological draw order (`retained_visual_drafts` oldest -> newest, then active `draft`)
    // so overlapping multi-brush composites never invert z-order by random `StrokeId` UUID.
    let local_rev_base = rendered_world.map_or(0, |w| w.revision).saturating_add(1);
    let retained_len = app.ui.world.retained_visual_drafts.len() as u64;
    if let Some(draft) = &app.ui.world.draft
        && app.session.worlds.active_account() == Some(&draft.account)
        && draft.stroke.viewport.camera.canvas == view.camera.canvas
    {
        let s = &draft.stroke;
        let draft_stroke = scene::Stroke {
            id: draft.id,
            canvas: view.camera.canvas,
            owner: draft.account.profile,
            revision: 0,
            anchor: s.anchor,
            points: s.points.clone(),
            width: s.width,
            color: s.color,
            erase: s.erase,
            brush: draft.brush.clone(),
            samples: (draft.samples.len() == s.points.len()).then(|| draft.samples.clone()),
            layer: draft.layer,
            preserve_alpha: draft.preserve_alpha,
        };
        if draft_stroke.brush.is_some() {
            local_brush_drafts.push(LocalBrushDraftSpec { id: draft.id, layer: draft.layer, drawing: draft.drawing, stroke: draft_stroke.clone() });
        }
        if seen_ids.insert(draft.id) {
            let rev = local_rev_base.saturating_add(1).saturating_add(retained_len);
            previews.push(SharedStroke {
                stroke: draft_stroke,
                device: draft.account.device,
                provenance: None,
                visible: true,
                created_revision: rev,
                changed_revision: rev,
            });
        }
    }
    let mut retained_brush_specs: Vec<LocalBrushDraftSpec> = Vec::new();
    for (idx, entry) in app.ui.world.retained_visual_drafts.iter().enumerate() {
        let draft = &entry.draft;
        if app.session.worlds.active_account() != Some(&draft.account) || draft.stroke.viewport.camera.canvas != view.camera.canvas || is_rendered(&draft.id) {
            continue;
        }
        let s = &draft.stroke;
        let draft_stroke = scene::Stroke {
            id: draft.id,
            canvas: view.camera.canvas,
            owner: draft.account.profile,
            revision: 0,
            anchor: s.anchor,
            points: s.points.clone(),
            width: s.width,
            color: s.color,
            erase: s.erase,
            brush: draft.brush.clone(),
            samples: (draft.samples.len() == s.points.len()).then(|| draft.samples.clone()),
            layer: draft.layer,
            preserve_alpha: draft.preserve_alpha,
        };
        if draft_stroke.brush.is_some() && local_draft_id != Some(draft.id) {
            retained_brush_specs.push(LocalBrushDraftSpec { id: draft.id, layer: draft.layer, drawing: false, stroke: draft_stroke.clone() });
        }
        if seen_ids.insert(draft.id) {
            let rev = local_rev_base.saturating_add(1).saturating_add(idx as u64);
            previews.push(SharedStroke {
                stroke: draft_stroke,
                device: draft.account.device,
                provenance: None,
                visible: true,
                created_revision: rev,
                changed_revision: rev,
            });
        }
    }
    // Active draft holds priority 0; append up to 7 most recent retained brush drafts (cap 8).
    let remaining_slots = LIVE_TILE_BRUSH_RING_CAP.saturating_sub(local_brush_drafts.len());
    for spec in retained_brush_specs.into_iter().rev().take(remaining_slots) {
        if !local_brush_drafts.iter().any(|existing| existing.id == spec.id) {
            local_brush_drafts.push(spec);
        }
    }
    (previews, local_brush_drafts)
}

fn tour_lookahead_viewport(app: &PhotocraftApp, current: &Viewport) -> Option<Viewport> {
    let playback = app.session.worlds.tour_playback.as_ref().filter(|p| p.playing)?;
    let active = app.session.worlds.active.as_ref()?;
    let tour = active.display.tours.get(&playback.tour)?;
    let frame = tour.frame_at(playback.elapsed_ms.saturating_add(250)).ok()?;
    Some(Viewport { camera: frame.camera, width: current.width, height: current.height })
}

fn preregister_cpu_anim_frames(
    mgr: &mut WorldTileManager,
    view: &Viewport,
    elapsed_ms: u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
) -> Result<(), String> {
    let Some(scene) = mgr.scene().cloned() else {
        return Ok(());
    };
    let Ok(vrect) = scene::spatial::viewport_world_rect(view) else {
        return Ok(());
    };
    let mut to_reg = Vec::new();
    for id in scene.query_world_rect_media(vrect) {
        if let Some(shared) = scene.world().media.get(&id)
            && shared.media.frames.len() > 1
            && let Ok((_, mf)) = shared.media.frame_at(elapsed_ms)
            && !mgr.has_media_frame(&mf.hash)
            && !to_reg.iter().any(|f: &MediaFrame| f.hash == mf.hash)
        {
            to_reg.push(mf.clone());
        }
    }
    for mf in to_reg {
        if let Some(decoded) = resolve_media(&mf).map_err(|e| e.to_string())? {
            mgr.register_media_frame(mf.hash, decoded);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_layer_stack_and_overlay(
    app: &PhotocraftApp,
    ui: &egui::Ui,
    view: &Viewport,
    p: &Presentation,
    active_canvas_id: scene::CanvasId,
    active_hidden_layers: u8,
    cursor: Option<u64>,
    density: f32,
) -> (LayerStackSpec, u8, Option<OwnedLayerOverlay>) {
    // Build live per-layer GPU compositing specification (`TRL-07`). In Live mode, read live layer
    // metadata directly from `active.display` plus any active opacity slider drag or debounced
    // reorder so visibility/opacity/blend/reorder updates render on Frame 0 with zero CPU bakes.
    let (stack, active_layer) = if cursor.is_some() {
        let rev_world = p.renderer.as_ref().map(WorldRenderer::world);
        let stack = rev_world.map_or_else(LayerStackSpec::default, |w| LayerStackSpec::from_world(w, 0, None, None));
        (stack, 0u8)
    } else if let Some(active) = app.session.worlds.active.as_ref() {
        let pending_opacity = app.ui.world.pending_layer_opacity.filter(|(c, ..)| *c == active_canvas_id).map(|(_, l, v, _)| (l, v));
        let order_override = app.ui.world.pending_layer_order.filter(|(c, ..)| *c == active_canvas_id).map(|(_, o, _)| o);
        let mut stack = LayerStackSpec::from_world(&active.display, active_hidden_layers, pending_opacity, order_override);
        if let Some((drag_layer, drag_opacity)) = app.ui.world.layer_opacity_drag
            && let Some(spec) = stack.layers.get_mut(usize::from(drag_layer))
        {
            spec.opacity = drag_opacity;
        }
        (stack, active.viewer.active_layer)
    } else {
        (LayerStackSpec::default(), 0u8)
    };

    // Rasterize any active straight-line or geometric shape drag into an isolated premul overlay
    // composited inside `WorldGpu` / `CpuTilePresenter` at exact `draft.layer` z-index + alpha lock.
    let overlay_surface = if p.gpu.is_some() {
        [((f64::from(view.width) * f64::from(density)).ceil() as u32).max(1), ((f64::from(view.height) * f64::from(density)).ceil() as u32).max(1)]
    } else {
        [
            ((f64::from(view.width) * f64::from(density)).ceil() as u32).clamp(1, 2048),
            ((f64::from(view.height) * f64::from(density)).ceil() as u32).clamp(1, 2048),
        ]
    };
    let active_overlay = if cursor.is_none() {
        if let Some(draft) = app.ui.world.line_draft.as_deref()
            && app.session.worlds.active_account() == Some(&draft.account)
            && draft.canvas == active_canvas_id
        {
            super::line::raster_overlay_for_gpu(draft, ui.ctx(), view, overlay_surface)
        } else if let Some(draft) = app.ui.world.shape_draft.as_deref()
            && app.session.worlds.active_account() == Some(&draft.account)
            && draft.canvas == active_canvas_id
        {
            super::shape::raster_overlay_for_gpu(draft, ui.ctx(), view, overlay_surface)
        } else {
            None
        }
    } else {
        None
    };
    (stack, active_layer, active_overlay)
}

fn sync_local_brush_ring(
    p: &mut Presentation,
    view: &Viewport,
    scope_gen: u64,
    target_lod: u8,
    local_brush_drafts: &[LocalBrushDraftSpec],
) -> Result<(), String> {
    p.smoothing_string = None;
    let gpu_brush_active = p.gpu.as_deref().is_some_and(crate::komaphone_world_gpu::WorldGpu::gpu_brush_active);
    p.live_tile_ring.sync_with_mode(scope_gen, target_lod, local_brush_drafts, gpu_brush_active)?;
    if let Some(active) = local_brush_drafts.first()
        && active.drawing
        && active.stroke.brush.as_deref().and_then(|b| b.smoothing.as_ref()).is_some_and(|sm| sm.pulled_string)
        && let Some(live) = p.live_tile_ring.get(active.id)
    {
        p.smoothing_string = live.smoothing_string(view);
    }
    Ok(())
}

type OwnedCpuLayerQuad = (WorldRect, [f32; 4], Arc<Vec<u8>>);

#[derive(Clone, Copy)]
struct CpuLocalBrushMeta {
    idx: usize,
    id: scene::StrokeId,
    layer: u8,
    noop_on_empty: bool,
}

#[derive(Default)]
struct CpuFallbackAccum {
    active_async: BTreeSet<LayerTileKey>,
    async_jobs: Vec<(LayerTileKey, u64, u64)>,
    gpu_satisfied: BTreeSet<LayerTileKey>,
    missing: Vec<LayerTileKey>,
    pending: usize,
    anim_pending: usize,
    pending_assets: usize,
    has_any_local_brush: bool,
}

fn are_cpu_preview_refs_aliased(previews: &[&SharedStroke]) -> bool {
    let mut any = false;
    for p in previews {
        if let Some(b) = p.stroke.brush.as_deref() {
            any = true;
            if !b.aliased {
                return false;
            }
        }
    }
    any
}

#[allow(clippy::too_many_arguments)]
fn collect_cpu_layer_quads(
    mgr: &mut WorldTileManager,
    layer_id: u8,
    visible: &[scene::spatial::TileKey],
    scope_gen: u64,
    elapsed_ms: u64,
    uv: [f32; 4],
    dynamic_items: &crate::komaphone_world_gpu::DynamicItems,
    previews: &[SharedStroke],
    local_meta: &[CpuLocalBrushMeta],
    skip_disk_fallback: bool,
    live_brushes: &mut [&mut LiveTileBrush],
    live_blend: Option<crate::komaphone_world_gpu::LiveBlendInput<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    dst: &mut Vec<OwnedCpuLayerQuad>,
    acc: &mut CpuFallbackAccum,
) -> Result<(), String> {
    let layer_seq = mgr.layer_edit_seq(layer_id);
    let mut live_blend_tiles = Vec::new();
    let layer_local_ids: Vec<scene::StrokeId> = local_meta.iter().filter(|m| m.layer == layer_id).map(|m| m.id).collect();
    for &tile in visible {
        let phys = tile.physical_rect();
        let lkey = LayerTileKey::new(tile, layer_id);
        if live_blend.is_some_and(|lb| lb.preview.layer == layer_id && lb.total_dirty.intersects(&phys)) {
            acc.has_any_local_brush = true;
            live_blend_tiles.push(tile);
            continue;
        }
        let has_peer_or_anim =
            dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == layer_id && !local_meta.iter().any(|m| m.id == *sid) && r.intersects(&phys))
                || dynamic_items.anim_media.iter().any(|(l, r, _)| *l == layer_id && r.intersects(&phys));
        let matching: Vec<CpuLocalBrushMeta> = local_meta
            .iter()
            .copied()
            .filter(|m| m.layer == layer_id && dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == layer_id && *sid == m.id && r.intersects(&phys)))
            .collect();
        if !matching.is_empty() {
            let all_noop_on_empty = matching.iter().all(|m| m.noop_on_empty);
            if !(all_noop_on_empty && !has_peer_or_anim && mgr.is_layer_tile_empty(lkey) && mgr.get_live_blend_layer_handoff(lkey).is_none()) {
                acc.has_any_local_brush = true;
                collect_cpu_local_brush_tile(
                    mgr,
                    layer_id,
                    tile,
                    scope_gen,
                    layer_seq,
                    elapsed_ms,
                    uv,
                    dynamic_items,
                    previews,
                    &matching,
                    &layer_local_ids,
                    live_brushes,
                    resolve_media,
                    dst,
                    acc,
                )?;
                continue;
            }
        }
        if has_peer_or_anim {
            collect_cpu_async_tile(mgr, lkey, scope_gen, layer_seq, elapsed_ms, uv, dynamic_items, skip_disk_fallback, dst, acc);
            continue;
        }
        collect_cpu_static_tile(mgr, lkey, uv, skip_disk_fallback, dst, acc);
    }
    if let Some(lb) = live_blend
        && !live_blend_tiles.is_empty()
    {
        let composed_batch =
            mgr.render_live_blend_layer_tiles(&live_blend_tiles, elapsed_ms, previews, lb.preview, resolve_media).map_err(|e| e.to_string())?;
        for (tile, res) in composed_batch {
            acc.pending_assets = acc.pending_assets.saturating_add(res.pending_assets.len());
            if let Some(rgba_vec) = res.rgba8 {
                dst.push((tile.logical_rect(), uv, Arc::new(rgba_vec)));
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_cpu_local_brush_tile(
    mgr: &mut WorldTileManager,
    layer_id: u8,
    tile: scene::spatial::TileKey,
    scope_gen: u64,
    layer_seq: u64,
    elapsed_ms: u64,
    uv: [f32; 4],
    dynamic_items: &crate::komaphone_world_gpu::DynamicItems,
    previews: &[SharedStroke],
    matching: &[CpuLocalBrushMeta],
    layer_local_ids: &[scene::StrokeId],
    live_brushes: &mut [&mut LiveTileBrush],
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    dst: &mut Vec<OwnedCpuLayerQuad>,
    acc: &mut CpuFallbackAccum,
) -> Result<(), String> {
    let lkey = LayerTileKey::new(tile, layer_id);
    let phys = tile.physical_rect();
    let has_anim = dynamic_items.anim_media.iter().any(|(l, r, _)| *l == layer_id && r.intersects(&phys));
    let bg_sig = if has_anim {
        crate::komaphone_world_gpu::compute_bg_anim_layer_tile_sig_excluding(scope_gen, layer_seq, layer_id, layer_local_ids, phys, dynamic_items)
    } else {
        0
    };
    let (composed, handoff_sid) = if matching.len() == 1
        && let Some(owner) = matching.first()
    {
        let live_r = match live_brushes.get_mut(owner.idx) {
            Some(lb) => {
                lb.ensure_lod(tile.lod);
                lb.raster_for_tile(tile).map_err(|e| e.to_string())?.map(|(_, r)| (owner.id, r))
            }
            None => None,
        };
        let batch = mgr
            .render_live_layer_tiles_nonblocking(layer_id, &[(tile, bg_sig, has_anim, live_r)], owner.id, elapsed_ms, previews, resolve_media)
            .map_err(|e| e.to_string())?;
        (batch.into_iter().next().map(|(_, res)| res), Some(owner.id))
    } else {
        for m in matching {
            if let Some(lb) = live_brushes.get_mut(m.idx) {
                lb.ensure_lod(tile.lod);
                let _ = lb.raster_for_tile(tile).map_err(|e| e.to_string())?;
            }
        }
        let mut active_previews: Vec<&SharedStroke> = previews
            .iter()
            .filter(|p| {
                p.visible
                    && p.stroke.layer == layer_id
                    && !mgr.scene().is_some_and(|s| s.world().strokes.contains_key(&p.stroke.id))
                    && stroke_world_rect(&p.stroke).is_ok_and(|r| r.intersects(&phys))
            })
            .collect();
        active_previews.sort_unstable_by_key(|p| (p.created_revision, p.device, p.stroke.id));
        let base_sid =
            active_previews.iter().find_map(|p| matching.iter().find(|m| m.id == p.stroke.id).map(|m| m.id)).or_else(|| matching.first().map(|m| m.id));
        let Some(base_sid) = base_sid else {
            return Ok(());
        };
        let base_batch = mgr
            .render_live_layer_tiles_nonblocking(layer_id, &[(tile, bg_sig, has_anim, None)], base_sid, elapsed_ms, &[], resolve_media)
            .map_err(|e| e.to_string())?;
        let Some((_, mut res)) = base_batch.into_iter().next() else {
            return Ok(());
        };
        let all_aliased = are_cpu_preview_refs_aliased(&active_previews);
        let mut current = res.rgba8;
        let mut rendered = 0usize;
        for shared in &active_previews {
            let live_raster = matching
                .iter()
                .find(|m| m.id == shared.stroke.id)
                .and_then(|m| live_brushes.get(m.idx))
                .and_then(|lb| lb.get_prepared_tile(tile))
                .map(|(_, r)| (shared.stroke.id, r));
            current = photocraft_engine::world_tiles::compose::composite_live_brush_onto_layer_rgba8(
                lkey,
                &shared.stroke,
                live_raster,
                current.as_deref(),
                all_aliased,
            )
            .map_err(|e| e.to_string())?;
            rendered = rendered.saturating_add(1);
        }
        res.rgba8 = current;
        res.rendered_objects = rendered;
        // Do not record a single-stroke `live_handoff` entry for a multi-stroke composite.
        (Some(res), None)
    };
    if let Some(res) = composed {
        acc.pending_assets = acc.pending_assets.saturating_add(res.pending_assets.len());
        let stale_anim = has_anim && bg_sig != 0 && mgr.get_valid_dynamic_layer_tile(lkey, bg_sig).is_none();
        if stale_anim {
            acc.active_async.insert(lkey);
            acc.async_jobs.push((lkey, bg_sig, elapsed_ms));
            acc.anim_pending += 1;
        }
        if res.used_stale_base {
            acc.pending += 1;
        }
        if let Some(rgba_vec) = res.rgba8 {
            let rgba8 = Arc::new(rgba_vec);
            if !res.used_stale_base
                && !stale_anim
                && res.pending_assets.is_empty()
                && let Some(hsid) = handoff_sid
            {
                mgr.record_live_layer_handoff(lkey, hsid, layer_seq, Arc::clone(&rgba8));
            }
            dst.push((tile.logical_rect(), uv, rgba8));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_cpu_async_tile(
    mgr: &mut WorldTileManager,
    lkey: LayerTileKey,
    scope_gen: u64,
    layer_seq: u64,
    elapsed_ms: u64,
    uv: [f32; 4],
    dynamic_items: &crate::komaphone_world_gpu::DynamicItems,
    skip_disk_fallback: bool,
    dst: &mut Vec<OwnedCpuLayerQuad>,
    acc: &mut CpuFallbackAccum,
) {
    let tile = lkey.tile;
    acc.active_async.insert(lkey);
    let dyn_sig = crate::komaphone_world_gpu::compute_dynamic_layer_tile_sig(scope_gen, layer_seq, lkey.layer, None, 0, tile.physical_rect(), dynamic_items);
    if let Some(hit) = mgr.get_valid_dynamic_layer_tile(lkey, dyn_sig) {
        if let Some(rgba8) = hit.rgba8 {
            dst.push((tile.logical_rect(), uv, rgba8));
        }
        return;
    }
    acc.async_jobs.push((lkey, dyn_sig, elapsed_ms));
    acc.anim_pending += 1;
    if let Some(prev) = mgr.get_any_valid_dynamic_layer_tile(lkey) {
        if let Some(rgba8) = prev.rgba8 {
            dst.push((tile.logical_rect(), uv, rgba8));
        }
    } else if let Some(stat) = mgr.get_any_layer_tile(lkey) {
        if let Some(rgba8) = stat.rgba8 {
            dst.push((tile.logical_rect(), uv, rgba8));
        }
        acc.pending += 1;
    } else {
        if !skip_disk_fallback && let Some(fb) = mgr.synthesize_layer_fallback_rgba8(lkey) {
            dst.push((tile.logical_rect(), uv, fb));
        }
        acc.pending += 1;
        acc.missing.push(lkey);
    }
}

fn collect_cpu_static_tile(
    mgr: &mut WorldTileManager,
    lkey: LayerTileKey,
    uv: [f32; 4],
    skip_disk_fallback: bool,
    dst: &mut Vec<OwnedCpuLayerQuad>,
    acc: &mut CpuFallbackAccum,
) {
    let tile = lkey.tile;
    if let Some(handoff_rgba) = mgr.get_live_blend_layer_handoff(lkey).cloned() {
        dst.push((tile.logical_rect(), uv, handoff_rgba));
        if !mgr.is_layer_tile_exhausted(lkey) {
            acc.pending += 1;
        }
        return;
    }
    if mgr.is_layer_tile_empty(lkey) {
        acc.gpu_satisfied.insert(lkey);
        return;
    }
    if let Some(hit) = mgr.get_valid_layer_tile(lkey) {
        acc.pending_assets = acc.pending_assets.saturating_add(hit.pending_assets);
        if hit.pending_assets == 0 {
            acc.gpu_satisfied.insert(lkey);
        }
        if let Some(rgba8) = hit.rgba8 {
            dst.push((tile.logical_rect(), uv, rgba8));
        }
        return;
    }
    let exhausted = mgr.is_layer_tile_exhausted(lkey);
    if !exhausted {
        acc.pending += 1;
    }
    if let Some(stale) = mgr.get_any_layer_tile(lkey) {
        if let Some(rgba8) = stale.rgba8 {
            dst.push((tile.logical_rect(), uv, rgba8));
        }
    } else {
        if !skip_disk_fallback && let Some(fb) = mgr.synthesize_layer_fallback_rgba8(lkey) {
            dst.push((tile.logical_rect(), uv, fb));
        }
        if !exhausted {
            acc.missing.push(lkey);
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn present_cpu_fallback(
    ctx: &egui::Context,
    presenter: &mut crate::komaphone_world_gpu::CpuTilePresenter,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    density: f32,
    elapsed_ms: u64,
    stack: &LayerStackSpec,
    active_layer: u8,
    previews: &[SharedStroke],
    live_tile_brush: Option<&mut LiveTileBrush>,
    live_blend: Option<crate::komaphone_world_gpu::LiveBlendInput<'_>>,
    overlay: Option<crate::komaphone_world_gpu::LayerOverlayInput<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    retain_stale_for_review: bool,
    stats: &mut crate::komaphone_world_gpu::Stats,
) -> Result<Option<egui::TextureId>, String> {
    let mut single: [&mut LiveTileBrush; 1];
    let brushes: &mut [&mut LiveTileBrush] = match live_tile_brush {
        Some(lb) => {
            single = [lb];
            &mut single[..]
        }
        None => &mut [],
    };
    present_cpu_fallback_with_ring(
        ctx,
        presenter,
        mgr,
        view,
        density,
        elapsed_ms,
        stack,
        active_layer,
        previews,
        brushes,
        live_blend,
        overlay,
        resolve_media,
        retain_stale_for_review,
        stats,
    )
}

#[allow(clippy::too_many_arguments)]
fn present_cpu_fallback_with_ring(
    ctx: &egui::Context,
    presenter: &mut crate::komaphone_world_gpu::CpuTilePresenter,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    density: f32,
    elapsed_ms: u64,
    stack: &LayerStackSpec,
    active_layer: u8,
    previews: &[SharedStroke],
    live_brushes: &mut [&mut LiveTileBrush],
    live_blend: Option<crate::komaphone_world_gpu::LiveBlendInput<'_>>,
    overlay: Option<crate::komaphone_world_gpu::LayerOverlayInput<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    retain_stale_for_review: bool,
    stats: &mut crate::komaphone_world_gpu::Stats,
) -> Result<Option<egui::TextureId>, String> {
    let completed_static = mgr.poll_completed();
    let budget = mgr.budget();
    let scope_gen = mgr.scope_gen();
    let canvas_scope = mgr.canvas_scope_id();
    presenter.sync_scope(scope_gen, canvas_scope);
    let cur_layer_seqs: [u64; LAYER_COUNT] = std::array::from_fn(|l| mgr.layer_edit_seq(l as u8));
    presenter.notify_layer_seqs(&cur_layer_seqs);
    let patch_assets_gen = mgr.patch_assets_gen();

    let target_lod = select_target_lod(view, density, budget.max_visible_tiles, presenter.last_lod()).map_err(|e| e.to_string())?;
    presenter.set_last_lod(target_lod);
    let visible = visible_tiles(view, target_lod, budget.max_visible_tiles).map_err(|e| e.to_string())?;
    preregister_cpu_anim_frames(mgr, view, elapsed_ms, resolve_media)?;
    let dynamic_items = crate::komaphone_world_gpu::collect_dynamic_items(mgr, view, previews, elapsed_ms)?;

    let w = ((f64::from(view.width) * f64::from(density)).ceil() as usize).clamp(1, 2048);
    let h = ((f64::from(view.height) * f64::from(density)).ceil() as usize).clamp(1, 2048);
    let settled_candidate = (!retain_stale_for_review
        && completed_static.is_empty()
        && previews.is_empty()
        && live_brushes.is_empty()
        && live_blend.is_none()
        && overlay.is_none()
        && dynamic_items.previews.is_empty()
        && dynamic_items.anim_media.is_empty())
    .then(|| CpuSettledKey {
        scope_gen,
        size: [w, h],
        view: view.clone(),
        density_bits: density.to_bits(),
        patch_assets_gen,
        stack: *stack,
        layer_edit_seqs: cur_layer_seqs,
    });
    if let Some(key) = settled_candidate.as_ref()
        && let Some(tex) = presenter.try_reuse_settled(key)
    {
        *stats = crate::komaphone_world_gpu::Stats {
            visible_tiles: visible.len(),
            pending_tiles: 0,
            anim_pending_tiles: 0,
            pending_assets: 0,
            target_lod,
            is_refining: false,
            layer_passes: 0,
            ..Default::default()
        };
        return Ok(Some(tex));
    }

    let mut local_meta: Vec<CpuLocalBrushMeta> = Vec::with_capacity(live_brushes.len());
    for (idx, lb) in live_brushes.iter().enumerate() {
        let lsid = lb.stroke_id();
        if let Some(preview) = previews.iter().find(|p| p.visible && p.stroke.id == lsid) {
            let lbl = preview.stroke.layer;
            let noop_on_empty = preview.stroke.erase || preview.stroke.preserve_alpha || stack.layers.get(usize::from(lbl)).is_some_and(|l| l.lock_alpha);
            local_meta.push(CpuLocalBrushMeta { idx, id: lsid, layer: lbl, noop_on_empty });
        }
    }
    let cold_initial_open = !presenter.has_presented_for_canvas(canvas_scope) && !retain_stale_for_review;
    let allow_initial_hold = cold_initial_open && presenter.within_initial_hold_window();

    let u0 = scene::spatial::TILE_APRON as f32 / scene::spatial::TILE_PHYSICAL as f32;
    let u1 = (scene::spatial::TILE_APRON + scene::spatial::TILE_LOGICAL) as f32 / scene::spatial::TILE_PHYSICAL as f32;
    let uv = [u0, u0, u1, u1];

    let mut owned_layers: [Vec<OwnedCpuLayerQuad>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());
    let mut acc = CpuFallbackAccum::default();
    let mut layer_passes = 0usize;

    for (layer_id, _) in stack.visible_layers_bottom_to_top() {
        let scene_has_layer = mgr.scene().is_some_and(|s| s.layer_object_count(layer_id) > 0);
        let has_layer_dynamic = live_blend.is_some_and(|lb| lb.preview.layer == layer_id)
            || local_meta.iter().any(|m| m.layer == layer_id)
            || dynamic_items.previews.iter().any(|(l, _, _)| *l == layer_id)
            || dynamic_items.anim_media.iter().any(|(l, _, _)| *l == layer_id);
        if !scene_has_layer && !has_layer_dynamic && !visible.iter().any(|&t| mgr.get_live_blend_layer_handoff(LayerTileKey::new(t, layer_id)).is_some()) {
            if overlay.is_some_and(|ov| ov.layer == layer_id) {
                layer_passes += 1;
            }
            continue;
        }
        let layer_idx = usize::from(layer_id);
        if let Some(dst) = owned_layers.get_mut(layer_idx) {
            collect_cpu_layer_quads(
                mgr,
                layer_id,
                &visible,
                scope_gen,
                elapsed_ms,
                uv,
                &dynamic_items,
                previews,
                &local_meta,
                allow_initial_hold,
                live_brushes,
                live_blend,
                resolve_media,
                dst,
                &mut acc,
            )?;
            if !dst.is_empty() || overlay.is_some_and(|ov| ov.layer == layer_id) {
                layer_passes += 1;
            }
        }
    }

    if !local_meta.is_empty() {
        let peer_only: Vec<SharedStroke> = previews.iter().filter(|p| !local_meta.iter().any(|m| m.id == p.stroke.id)).cloned().collect();
        mgr.schedule_dynamic_layer_tiles(acc.active_async, &acc.async_jobs, &peer_only);
    } else {
        mgr.schedule_dynamic_layer_tiles(acc.active_async, &acc.async_jobs, previews);
    }
    let empty_stale = BTreeSet::new();
    mgr.schedule_view_layers(&ScheduleViewRequest {
        view,
        target_lod,
        visible_tiles: &visible,
        visible_layer_mask: stack.visible_mask(),
        active_layer,
        missing_no_fallback: &acc.missing,
        stale_same_lod: &empty_stale,
        gpu_satisfied: &acc.gpu_satisfied,
        allow_prefetch: !acc.has_any_local_brush,
    });
    let pending = acc.pending;
    let anim_pending = acc.anim_pending;
    let pending_assets = acc.pending_assets;
    let incomplete = pending > 0 || anim_pending > 0;
    if allow_initial_hold && incomplete && presenter.begin_or_continue_initial_hold() {
        *stats = crate::komaphone_world_gpu::Stats {
            visible_tiles: visible.len(),
            pending_tiles: pending,
            anim_pending_tiles: anim_pending,
            pending_assets,
            target_lod,
            is_refining: true,
            layer_passes: 0,
            ..Default::default()
        };
        return Ok(None);
    }
    let refs: [Vec<CpuLayerQuad<'_>>; LAYER_COUNT] =
        std::array::from_fn(|l| owned_layers.get(l).map_or_else(Vec::new, |v| v.iter().map(|(r, u, b)| (*r, *u, b.as_slice())).collect()));
    let tex = presenter.present_layers_for_review(
        ctx,
        CpuPresentParams { view, density, scope_gen, incomplete, retain_stale_for_review, stack, layer_quads: &refs, overlay },
    )?;
    presenter.finish_initial_hold();
    let is_clean_static = !incomplete && pending_assets == 0 && !acc.has_any_local_brush;
    presenter.record_settled(if is_clean_static { settled_candidate } else { None });
    *stats = crate::komaphone_world_gpu::Stats {
        visible_tiles: visible.len(),
        pending_tiles: pending,
        anim_pending_tiles: anim_pending,
        pending_assets,
        target_lod,
        is_refining: pending > 0 || ((retain_stale_for_review || presenter.is_holding_post_scope()) && incomplete),
        layer_passes,
        ..Default::default()
    };
    Ok(Some(tex))
}

#[cfg(test)]
mod b8_render_tests {
    use super::*;
    use photocraft_engine::scene::{OwnerId, Point, Srgba, Wide, coordinates, shared::DeviceId};
    use photocraft_engine::world_flood_fill::build_fill_patch;
    use photocraft_engine::worlds::Account;

    fn test_scope() -> (scene::CanvasId, OwnerId, Scope) {
        let canvas = scene::CanvasId::new(&"1".repeat(32)).unwrap();
        let profile = OwnerId::new(&"2".repeat(32)).unwrap();
        let device = DeviceId::new(&"3".repeat(32)).unwrap();
        let account = Account { endpoint: "https://example.invalid".into(), profile, device };
        (canvas, profile, Scope { activation: 1, account, canvas })
    }

    #[test]
    fn ew20_preparing_overlay_suppressed_on_live_renderable_and_skips_requeue_on_identical_display() {
        let (canvas, profile, scope) = test_scope();
        let world = Arc::new(WorldState::new(canvas, profile, "EW20".into()).unwrap());
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut p = Presentation::default();
        let live_key = Key { scope: scope.clone(), revision: Revision::Live { canonical: 0, display: 0, pending: 0 } };
        p.install(renderer, live_key.clone());
        p.key = Some(live_key);
        p.can_render_current = true;
        p.preparing = true;
        p.preparing_since = Some(web_time::Instant::now() - std::time::Duration::from_secs(2));
        assert!(!p.shows_preparing_overlay(), "Live mode with can_render_current must suppress Preparing overlay");

        p.can_render_current = false;
        assert!(p.shows_preparing_overlay(), "Live mode without renderable frame still shows Preparing overlay");

        p.key = Some(Key { scope: scope.clone(), revision: Revision::Review { end: 5, position: 2 } });
        p.can_render_current = true;
        assert!(p.shows_preparing_overlay(), "Review mode past 300 ms keeps Preparing overlay");

        // Pure canonical/pending change with identical display skips worker request (even with worker = None!).
        p.key = Some(Key { scope: scope.clone(), revision: Revision::Live { canonical: 0, display: 0, pending: 1 } });
        p.ready = Some(Key { scope: scope.clone(), revision: Revision::Live { canonical: 0, display: 0, pending: 0 } });
        p.preparing = false;
        let acked = Key { scope, revision: Revision::Live { canonical: 0, display: 0, pending: 0 } };
        p.request_if_needed(&acked, || Arc::clone(&world)).expect("identical display must skip worker queueing");
        assert!(!p.preparing);
        assert_eq!(p.key.as_ref(), Some(&acked));
    }

    #[test]
    fn committed_fill_patch_handoff_populates_isolated_layer_tile_including_non_normal_blend_and_alpha_lock() {
        use photocraft_engine::scene::shared::PatchId;
        let (canvas, profile, scope) = test_scope();
        let view = Viewport { camera: coordinates::home(canvas), width: 64, height: 64 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let pid = PatchId::new(&"9".repeat(32)).unwrap();
        let mask = vec![255u8; 8 * 8];
        let (mut patch, blobs) = build_fill_patch(pid, canvas, profile, 1, Srgba { rgba: [0.0, 0.5, 1.0, 1.0] }, &view, [0, 0], [4, 4, 12, 12], &mask).unwrap();
        patch.preserve_alpha = false;
        let world = Arc::new(WorldState::new(canvas, profile, "FillHandoff".into()).unwrap());
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let sk = ScopeKey::new(1, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr.set_scope(sk, Arc::clone(renderer.index()));

        let mut p = Presentation { tile_manager: Some(mgr), last_view_lod: Some((view.clone(), lod)), ..Default::default() };
        p.apply_committed_fill_patch_handoff(canvas, &patch, &blobs[0].1);

        let vis = visible_tiles(&view, lod, 144).unwrap();
        let any_handoff = vis.iter().any(|&t| p.tile_manager.as_ref().unwrap().get_live_blend_layer_handoff(LayerTileKey::new(t, 1)).is_some());
        assert!(any_handoff, "committed fill patch must populate per-layer handoff on Frame 0");
        let any_l0 = vis.iter().any(|&t| p.tile_manager.as_ref().unwrap().get_live_blend_layer_handoff(LayerTileKey::new(t, 0)).is_some());
        assert!(!any_l0, "layer-1 fill patch must not touch layer-0 handoff");
    }

    #[test]
    fn camera_jump_telemetry_detects_gt_100px_unexpected_and_bounds_events_and_logs() {
        let (canvas, _, _) = test_scope();
        let unit = coordinates::local_unit(0).unwrap();
        let view_at =
            |x: i128| Viewport { camera: coordinates::target(canvas, Point { x: Wide(x * unit), y: Wide(0) }, 0, 1.0).unwrap(), width: 800, height: 600 };
        let mut p = Presentation::default();
        p.observe_camera_telemetry(1, canvas, &view_at(0), false, false, 0, "t");
        // Small move <= 100 px ignored.
        p.observe_camera_telemetry(1, canvas, &view_at(80), false, false, 0, "t");
        assert!(p.camera_jump_events.is_empty());
        // Large expected move ignored.
        p.observe_camera_telemetry(1, canvas, &view_at(500), false, true, 0, "t");
        assert!(p.camera_jump_events.is_empty());
        // Many unexpected large jumps are bounded at MAX_CAMERA_JUMP_EVENTS and log at most once per cooldown.
        for i in 1..=(MAX_CAMERA_JUMP_EVENTS as i128 + 10) {
            p.observe_camera_telemetry(1, canvas, &view_at(500 + i * 250), false, false, 2, "t");
        }
        assert_eq!(p.camera_jump_events.len(), MAX_CAMERA_JUMP_EVENTS);
        assert_eq!(p.camera_jump_log_count, 1, "log cooldown must prevent spamming on rapid jumps");
    }

    #[test]
    fn s02a_retained_same_scope_texture_paints_during_review_preparation_and_clears_on_scope_switch() {
        let (canvas_a, profile, scope_a) = test_scope();
        let canvas_b = scene::CanvasId::new(&"8".repeat(32)).unwrap();
        let mut scope_b = scope_a.clone();
        scope_b.canvas = canvas_b;

        let ctx = egui::Context::default();
        let tex = ctx.load_texture("s02a-retained", egui::ColorImage::filled([4, 4], egui::Color32::from_rgb(200, 40, 40)), Default::default());
        let tex_id = tex.id();

        // Build an app with a connected same-scope canvas in Review mode lacking full history (`!has_full_history()`),
        // so `paint_inner` returns `Ok(None)` during Review preparation.
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.activation = scope_a.activation;
        app.session.worlds.account = Some(scope_a.account.clone());
        let mut world = WorldState::new(canvas_a, profile, "S02a".into()).unwrap();
        let stroke = scene::Stroke {
            id: scene::StrokeId::new(&"4".repeat(32)).unwrap(),
            canvas: canvas_a,
            owner: profile,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 4.0,
            color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
            erase: false,
            points: vec![[0.0, 0.0], [10.0, 10.0]],
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        world
            .apply(&scene::shared::AcceptedOp {
                revision: 1,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&"5".repeat(32)).unwrap(),
                    canvas: canvas_a,
                    author: profile,
                    device: scope_a.account.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: scene::shared::Edit::AddStroke { stroke },
                },
            })
            .unwrap();
        let ckpt_world = Arc::new(WorldState::from_checkpoint(world.to_checkpoint()).unwrap());
        assert!(!ckpt_world.has_full_history(), "checkpoint world must lack full history to trigger Ok(None)");
        let mut review = scene::shared::review::ReviewState::first_visit(canvas_a, profile, 0).unwrap();
        review.begin(1).unwrap();
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas: canvas_a,
                name: "S02a".into(),
                initial_name: "S02a".into(),
                owner: profile,
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(&ckpt_world),
            display: ckpt_world,
            viewer: photocraft_engine::worlds::Viewer {
                camera: coordinates::home(canvas_a),
                active_layer: 0,
                hidden_layers: 0,
                bookmarks: vec![],
                review: Some(review),
            },
            pending: 0,
            notice: None,
        });
        app.world_render.activation = scope_a.activation;
        app.world_render.key = Some(Key { scope: scope_a.clone(), revision: Revision::Live { canonical: 1, display: 1, pending: 0 } });
        app.world_render.texture = Some(tex_id);
        app.world_render.texture_scope = Some(scope_a.clone());

        let view = Viewport { camera: coordinates::home(canvas_a), width: 128, height: 128 };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(128.0, 128.0));
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint(&mut app, ui, rect, &view, false);
        });
        out.textures_delta.clear();
        let drew_retained = out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Mesh(m) if m.texture_id == tex_id));
        assert!(drew_retained, "same-scope retained texture must draw during !has_full_history() Review preparation instead of flashing blank white");

        // Switching to a different canvas scope must clear the retained texture and NOT draw Canvas A's texture.
        app.world_render.texture_scope = Some(scope_b);
        let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint(&mut app, ui, rect, &view, false);
        });
        out2.textures_delta.clear();
        let drew_cross_scope = out2.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Mesh(m) if m.texture_id == tex_id));
        assert!(!drew_cross_scope, "different-scope texture must be purged and never drawn across canvas switch");
        assert!(app.world_render.texture.is_none());
    }

    #[test]
    fn s04b_is_live_undo_or_hide_detects_peer_interleaved_hide_before_shifted_local_pending_op() {
        let canvas = scene::CanvasId::new(&"1".repeat(32)).unwrap();
        let author = scene::OwnerId::new(&"2".repeat(32)).unwrap();
        let peer_dev = scene::shared::DeviceId::new(&"3".repeat(32)).unwrap();
        let local_dev = scene::shared::DeviceId::new(&"4".repeat(32)).unwrap();

        let make_stroke = |hex_ch: &str, x: f64| scene::Stroke {
            id: scene::StrokeId::new(&hex_ch.repeat(32)).unwrap(),
            canvas,
            owner: author,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 4.0,
            color: scene::Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            points: vec![[x, 0.0], [x + 10.0, 0.0]],
            brush: None,
            samples: None,
            preserve_alpha: false,
        };

        // Base rev 1: peer stroke `a` (visible).
        let mut base = scene::shared::WorldState::new(canvas, author, "InterleavedUndo".into()).unwrap();
        let stroke_a = make_stroke("a", 0.0);
        let stroke_a_id = stroke_a.id;
        base.apply(&scene::shared::AcceptedOp {
            revision: 1,
            op: scene::shared::WorldOp {
                id: scene::shared::OpId::new(&"a".repeat(32)).unwrap(),
                canvas,
                author,
                device: peer_dev,
                sequence: 1,
                authority_epoch: 1,
                action: scene::shared::Edit::AddStroke { stroke: stroke_a },
            },
        })
        .unwrap();

        // Old optimistic display (rev 2): base + pending local stroke `b` at rev 2.
        let local_op = scene::shared::WorldOp {
            id: scene::shared::OpId::new(&"b".repeat(32)).unwrap(),
            canvas,
            author,
            device: local_dev,
            sequence: 1,
            authority_epoch: 1,
            action: scene::shared::Edit::AddStroke { stroke: make_stroke("b", 40.0) },
        };
        let mut old = base.clone();
        old.apply(&scene::shared::AcceptedOp { revision: 2, op: local_op.clone() }).unwrap();

        // New display (rev 3): peer hides stroke `a` at rev 2, shifting pending local stroke `b` to rev 3!
        let mut new = base;
        new.apply(&scene::shared::AcceptedOp {
            revision: 2,
            op: scene::shared::WorldOp {
                id: scene::shared::OpId::new(&"c".repeat(32)).unwrap(),
                canvas,
                author,
                device: peer_dev,
                sequence: 2,
                authority_epoch: 1,
                action: scene::shared::Edit::SetStrokeVisible { stroke: stroke_a_id, visible: false },
            },
        })
        .unwrap();
        new.apply(&scene::shared::AcceptedOp { revision: 3, op: local_op }).unwrap();

        // `new.events_after(2, 1)` only sees rev 3 (`AddStroke b`), so the old buggy shortcut missed
        // the peer undo at rev 2. With the prefix guard, `is_live_undo_or_hide` MUST return `true`!
        assert!(is_live_undo_or_hide(&old, &new), "peer SetStrokeVisible interleaved at R+1 before shifted local op at R+2 must be detected");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn ew23_10_collect_cpu_static_tile_handoff_respects_is_layer_tile_exhausted() {
        let (canvas, profile, scope) = test_scope();
        let mut world = WorldState::new(canvas, profile, "EW23-10-Exhaust".into()).unwrap();
        let all = photocraft_paint::presets::builtin();
        let b = photocraft_paint::presets::find(&all, "Hard Round").unwrap().brush.clone();
        let mut sb = photocraft_engine::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();
        sb.tip = photocraft_engine::scene::brush::BrushTip::Sampled { width: 8, height: 8, png_b64: "iVBORw0KGgoAAAAA".into() };
        let bad_stroke = scene::Stroke {
            id: scene::StrokeId::new(&"6".repeat(32)).unwrap(),
            canvas,
            owner: profile,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 16.0,
            color: Srgba { rgba: [0.9, 0.1, 0.1, 1.0] },
            erase: false,
            points: vec![[20.0, 20.0], [100.0, 100.0]],
            brush: Some(Box::new(sb)),
            samples: None,
            preserve_alpha: false,
        };
        world
            .apply(&scene::shared::AcceptedOp {
                revision: 1,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&"7".repeat(32)).unwrap(),
                    canvas,
                    author: profile,
                    device: scope.account.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: scene::shared::Edit::AddStroke { stroke: bad_stroke },
                },
            })
            .unwrap();
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let sk = ScopeKey::new(1, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr.set_scope(sk, Arc::clone(renderer.index()));

        let pt = coordinates::point(&scene::RegionKey::default(), [128.0, 128.0]).unwrap();
        let view = Viewport { camera: coordinates::target(canvas, pt, 0, 1.0).unwrap(), width: 256, height: 256 };
        let tile = TileKey::new(94, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);
        let empty = BTreeSet::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !mgr.is_layer_tile_exhausted(lkey) {
            let _ = mgr.poll_completed();
            mgr.schedule_view_layers(&ScheduleViewRequest {
                view: &view,
                target_lod: 94,
                active_layer: 0,
                visible_layer_mask: 1,
                visible_tiles: &[tile],
                gpu_satisfied: &empty,
                missing_no_fallback: &[lkey],
                stale_same_lod: &empty,
                allow_prefetch: false,
            });
            assert!(std::time::Instant::now() < deadline, "tile failed to exhaust");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Record a live-blend handoff on the exhausted tile and verify `collect_cpu_static_tile`
        // draws the handoff quad WITHOUT incrementing `acc.pending`.
        let rgba = Arc::new(vec![128u8; (scene::spatial::TILE_PHYSICAL * scene::spatial::TILE_PHYSICAL * 4) as usize]);
        mgr.record_live_blend_layer_handoff(lkey, mgr.layer_edit_seq(0), rgba);
        let mut dst = Vec::new();
        let mut acc = CpuFallbackAccum::default();
        collect_cpu_static_tile(&mut mgr, lkey, [0.0, 0.0, 1.0, 1.0], false, &mut dst, &mut acc);
        assert_eq!(dst.len(), 1, "handoff quad must still draw");
        assert_eq!(acc.pending, 0, "exhausted live-blend handoff tile must not increment acc.pending or spin is_refining");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn ew23_11_safe_gpu_cold_open_skips_frame0_disk_fallback_and_holds_up_to_600ms() {
        let (canvas, profile, scope) = test_scope();
        let mut world = WorldState::new(canvas, profile, "EW23-11-ColdHold".into()).unwrap();
        let s0 = scene::Stroke {
            id: scene::StrokeId::new(&"8".repeat(32)).unwrap(),
            canvas,
            owner: profile,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 32.0,
            color: Srgba { rgba: [0.9, 0.1, 0.1, 1.0] },
            erase: false,
            points: vec![[20.0, 20.0], [160.0, 160.0]],
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        let s1 = scene::Stroke {
            id: scene::StrokeId::new(&"9".repeat(32)).unwrap(),
            layer: 1,
            color: Srgba { rgba: [0.1, 0.2, 0.9, 1.0] },
            points: vec![[20.0, 160.0], [160.0, 20.0]],
            ..s0.clone()
        };
        for (rev, stroke) in [(1u64, s0), (2u64, s1)] {
            world
                .apply(&scene::shared::AcceptedOp {
                    revision: rev,
                    op: scene::shared::WorldOp {
                        id: scene::shared::OpId::new(&format!("{rev:032x}")).unwrap(),
                        canvas,
                        author: profile,
                        device: scope.account.device,
                        sequence: rev,
                        authority_epoch: 1,
                        action: scene::shared::Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let sk = ScopeKey::new(1, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr.set_scope(sk, Arc::clone(renderer.index()));

        let ctx = egui::Context::default();
        let pt = coordinates::point(&scene::RegionKey::default(), [100.0, 100.0]).unwrap();
        let view = Viewport { camera: coordinates::target(canvas, pt, 0, 1.0).unwrap(), width: 256, height: 256 };
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        let mut p = Presentation::default();
        // Frame 0 on cold Safe-GPU canvas open: tiles are uncached -> MUST hold presentation (Ok(None)),
        // set cpu_initial_hold_active so `shows_preparing_overlay()` is true, and keep `is_refining == true`.
        let frame0 =
            present_cpu_fallback(&ctx, &mut p.cpu_presenter, &mut mgr, &view, 1.0, 0, &stack, 0, &[], None, None, None, &mut resolve, false, &mut p.stats)
                .unwrap();
        assert!(frame0.is_none(), "Frame 0 on cold Safe-GPU open must hold presentation while initial tiles load");
        p.cpu_initial_hold_active = true;
        assert!(p.shows_preparing_overlay(), "shows_preparing_overlay must stay true during Frame-0 hold");
        assert!(p.stats.is_refining, "is_refining must stay true during Frame-0 hold");

        // Once target-LOD tiles arrive, the hold releases cleanly and presents all layers!
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut landed = None;
        while std::time::Instant::now() < deadline {
            if let Some(tex) =
                present_cpu_fallback(&ctx, &mut p.cpu_presenter, &mut mgr, &view, 1.0, 0, &stack, 0, &[], None, None, None, &mut resolve, false, &mut p.stats)
                    .unwrap()
            {
                p.cpu_initial_hold_active = false;
                landed = Some(tex);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(landed.is_some(), "hold must release once initial target-LOD tiles arrive");
        assert!(!p.shows_preparing_overlay(), "preparing overlay must clear after hold releases");
        assert_eq!(p.stats.pending_tiles, 0, "all target-LOD tiles should be present on release");

        // Also verify 600 ms timeout expiry releases the hold cleanly even while tiles remain incomplete.
        let mut p2 = Presentation::default();
        let mut mgr2 = WorldTileManager::new(TileBudget::conservative(), None);
        let sk2 = ScopeKey::new(2, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr2.set_scope(sk2, Arc::clone(renderer.index()));
        let f0 =
            present_cpu_fallback(&ctx, &mut p2.cpu_presenter, &mut mgr2, &view, 1.0, 0, &stack, 0, &[], None, None, None, &mut resolve, false, &mut p2.stats)
                .unwrap();
        assert!(f0.is_none());
        p2.cpu_presenter.expire_initial_hold_for_test();
        let after_timeout =
            present_cpu_fallback(&ctx, &mut p2.cpu_presenter, &mut mgr2, &view, 1.0, 0, &stack, 0, &[], None, None, None, &mut resolve, false, &mut p2.stats)
                .unwrap();
        assert!(after_timeout.is_some(), "hold must release cleanly once 600 ms elapses");
    }

    #[test]
    fn ew23_08_cpu_fallback_skips_live_tile_brush_on_empty_tiles_under_alpha_lock_or_clear() {
        let (canvas, profile, scope) = test_scope();
        let peer_profile = OwnerId::new(&"b".repeat(32)).unwrap();
        let peer_dev = DeviceId::new(&"c".repeat(32)).unwrap();
        let all = photocraft_paint::presets::builtin();
        let b = photocraft_paint::presets::find(&all, "Hard Round").unwrap().brush.clone();
        let sb = photocraft_engine::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();

        // Populate ONLY tile (0, 0) at target LOD; leave tile (-1, 0) empty.
        let mut world = WorldState::new(canvas, profile, "EW23-08-CPU".into()).unwrap();
        let static_stroke = scene::Stroke {
            id: scene::StrokeId::new(&"d".repeat(32)).unwrap(),
            canvas,
            owner: profile,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 24.0,
            color: Srgba { rgba: [0.9, 0.2, 0.2, 1.0] },
            erase: false,
            points: vec![[40.0, 40.0], [180.0, 120.0]],
            brush: Some(Box::new(sb.clone())),
            samples: None,
            preserve_alpha: false,
        };
        world
            .apply(&scene::shared::AcceptedOp {
                revision: 1,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&"e".repeat(32)).unwrap(),
                    canvas,
                    author: profile,
                    device: scope.account.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: scene::shared::Edit::AddStroke { stroke: static_stroke },
                },
            })
            .unwrap();
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let sk = ScopeKey::new(1, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr.set_scope(sk, Arc::clone(renderer.index()));

        let ctx = egui::Context::default();
        let pt = coordinates::point(&scene::RegionKey::default(), [0.0, 80.0]).unwrap();
        let view = Viewport { camera: coordinates::target(canvas, pt, 0, 1.0).unwrap(), width: 512, height: 256 };
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let target_lod = select_target_lod(&view, 1.0, mgr.budget().max_visible_tiles, None).unwrap();
        let empty_tile = TileKey::new(target_lod, -1, 0).unwrap();
        let populated_tile = TileKey::new(target_lod, 0, 0).unwrap();
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        let mut presenter = crate::komaphone_world_gpu::CpuTilePresenter::default();
        let mut stats = crate::komaphone_world_gpu::Stats::default();
        // Finish initial hold so CPU fallback runs immediately.
        presenter.sync_scope(mgr.scope_gen(), mgr.canvas_scope_id());
        presenter.finish_initial_hold();

        let live_stroke = scene::Stroke {
            id: scene::StrokeId::new(&"f".repeat(32)).unwrap(),
            canvas,
            owner: profile,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 20.0,
            color: Srgba { rgba: [0.1, 0.2, 0.9, 1.0] },
            erase: false,
            points: vec![[-160.0, 80.0], [140.0, 80.0]],
            brush: Some(Box::new(sb.clone())),
            samples: None,
            preserve_alpha: true,
        };
        let mut ltb = LiveTileBrush::new(&live_stroke, target_lod).unwrap();
        let preview = SharedStroke {
            stroke: live_stroke.clone(),
            device: scope.account.device,
            provenance: None,
            visible: true,
            created_revision: 2,
            changed_revision: 2,
        };
        let _ = present_cpu_fallback(
            &ctx,
            &mut presenter,
            &mut mgr,
            &view,
            1.0,
            0,
            &stack,
            0,
            std::slice::from_ref(&preview),
            Some(&mut ltb),
            None,
            None,
            &mut resolve,
            false,
            &mut stats,
        )
        .unwrap();
        assert!(ltb.get_prepared_tile(empty_tile).is_none(), "CPU fallback must skip LiveTileBrush on empty Alpha-Lock tile");
        assert!(ltb.get_prepared_tile(populated_tile).is_some(), "CPU fallback must still prepare populated tile");

        // With an active peer preview on empty_tile, CPU fallback MUST still prepare empty_tile!
        let peer_stroke = scene::Stroke {
            id: scene::StrokeId::new(&"a".repeat(32)).unwrap(),
            owner: peer_profile,
            points: vec![[-180.0, 40.0], [-60.0, 120.0]],
            preserve_alpha: false,
            ..live_stroke
        };
        let peer_preview = SharedStroke { stroke: peer_stroke, device: peer_dev, provenance: None, visible: true, created_revision: 2, changed_revision: 2 };
        let mut ltb2 = LiveTileBrush::new(&preview.stroke, target_lod).unwrap();
        let _ = present_cpu_fallback(
            &ctx,
            &mut presenter,
            &mut mgr,
            &view,
            1.0,
            0,
            &stack,
            0,
            &[peer_preview, preview],
            Some(&mut ltb2),
            None,
            None,
            &mut resolve,
            false,
            &mut stats,
        )
        .unwrap();
        assert!(ltb2.get_prepared_tile(empty_tile).is_some(), "CPU fallback must still run live brush when peer preview occupies empty tile");
    }

    #[test]
    fn ew24_04_refining_yields_to_worker_wakeup_unless_gpu_budget_throttled_or_hold_timer_active() {
        let d16 = std::time::Duration::from_millis(16);
        let d250 = std::time::Duration::from_millis(250);
        let d600 = std::time::Duration::from_millis(600);

        // 1. Native refining with pending tiles and unsaturated GPU upload/mip budgets requests ZERO immediate repaint.
        assert_eq!(
            decide_refining_repaint(true, 2, false, false, None),
            RefiningRepaint::None,
            "native refining without throttled GPU work or hold timer must sleep cleanly for WorkerPool wakeup"
        );
        assert_eq!(
            decide_refining_repaint(false, 3, false, false, None),
            RefiningRepaint::None,
            "native anim_pending_tiles without throttled GPU work must sleep cleanly for WorkerPool wakeup"
        );

        // 2. Saturated GPU upload/mip budget or pending overview uploads requests immediate repaint.
        assert_eq!(
            decide_refining_repaint(true, 0, false, true, None),
            RefiningRepaint::Immediate,
            "saturated GPU upload/mip budget must request immediate repaint"
        );
        assert_eq!(decide_refining_repaint(false, 0, false, true, None), RefiningRepaint::Immediate, "pending overview uploads must request immediate repaint");

        // 3. Active review/initial hold or retry-backoff timer schedules a finite deadline (never immediate spin).
        assert_eq!(
            decide_refining_repaint(true, 0, false, false, Some(d600)),
            RefiningRepaint::After(d600),
            "active hold timer must schedule bounded repaint_after"
        );
        assert_eq!(
            decide_refining_repaint(true, 0, true, false, Some(d250)),
            RefiningRepaint::After(d16),
            "animated media combines with hold timer via minimum finite duration"
        );
        assert_eq!(decide_refining_repaint(false, 0, true, false, None), RefiningRepaint::After(d16));
        assert_eq!(decide_refining_repaint(false, 0, false, false, None), RefiningRepaint::None);

        // 4. End-to-end Safe-GPU Frame-0 initial hold schedules a bounded deadline (<= 600ms, NOT Duration::ZERO spin!).
        let (canvas, profile, scope) = test_scope();
        let mut world = WorldState::new(canvas, profile, "EW24-04-Hold".into()).unwrap();
        let stroke = scene::Stroke {
            id: scene::StrokeId::new(&"7".repeat(32)).unwrap(),
            canvas,
            owner: profile,
            revision: 0,
            layer: 0,
            anchor: scene::RegionKey::default(),
            width: 24.0,
            color: Srgba { rgba: [0.9, 0.2, 0.2, 1.0] },
            erase: false,
            points: vec![[10.0, 10.0], [180.0, 180.0]],
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        world
            .apply(&scene::shared::AcceptedOp {
                revision: 1,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&"8".repeat(32)).unwrap(),
                    canvas,
                    author: profile,
                    device: scope.account.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: scene::shared::Edit::AddStroke { stroke },
                },
            })
            .unwrap();
        let world_arc = Arc::new(world);
        let renderer = WorldRenderer::new(&world_arc).unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.activation = scope.activation;
        app.session.worlds.account = Some(scope.account.clone());
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                name: "EW24-04-Hold".into(),
                initial_name: "EW24-04-Hold".into(),
                owner: profile,
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(&world_arc),
            display: Arc::clone(&world_arc),
            viewer: photocraft_engine::worlds::Viewer { camera: coordinates::home(canvas), active_layer: 0, hidden_layers: 0, bookmarks: vec![], review: None },
            pending: 0,
            notice: None,
        });
        let ready_key = Key { scope: scope.clone(), revision: Revision::Live { canonical: 1, display: 1, pending: 0 } };
        let wakeups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let wakeups_cb = Arc::clone(&wakeups);
        mgr.set_wakeup(Arc::new(move || {
            wakeups_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }));
        mgr.set_scope(
            ScopeKey::new(scope.activation, &scope.account.endpoint, scope.account.profile.as_str(), scope.account.device.as_str(), scope.canvas, None),
            Arc::clone(renderer.index()),
        );
        app.world_render.activation = scope.activation;
        app.world_render.tile_manager = Some(mgr);
        app.world_render.install(renderer, ready_key.clone());
        app.world_render.key = Some(ready_key);
        let ctx = egui::Context::default();
        // Warm up egui's initial layout pass so frame-0 warmup repaints do not mask paint()'s own repaint delay.
        for _ in 0..2 {
            let mut warm = ctx.run_ui(egui::RawInput::default(), |_| {});
            warm.textures_delta.clear();
        }
        let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(256.0, 256.0));
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            paint(&mut app, ui, rect, &view, false);
        });
        out.textures_delta.clear();
        if app.world_render.cpu_initial_hold_active {
            let delay = out.viewport_output.get(&egui::ViewportId::ROOT).map_or(std::time::Duration::MAX, |vo| vo.repaint_delay);
            assert!(
                delay >= std::time::Duration::from_millis(16) && delay <= std::time::Duration::from_millis(600),
                "cpu_initial_hold_active must schedule finite bounded timer instead of 0ms spin, got {delay:?}"
            );
        } else if app.world_render.stats.is_refining {
            let delay = out.viewport_output.get(&egui::ViewportId::ROOT).map_or(std::time::Duration::MAX, |vo| vo.repaint_delay);
            assert!(delay > std::time::Duration::ZERO, "native CPU refining with unsaturated budget must not spin at 0ms, got {delay:?}");
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while wakeups.load(std::sync::atomic::Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            wakeups.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "WorldTileManager::set_wakeup must notify UI directly when background workers complete tiles"
        );
    }

    #[test]
    fn wscf02_paint_uses_theme_canvas_backdrop_when_ok_none_without_retained_texture() {
        let (canvas, profile, scope) = test_scope();
        let world = Arc::new(WorldState::new(canvas, profile, "WSCF02-Backdrop".into()).unwrap());
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.activation = scope.activation;
        app.session.worlds.account = Some(scope.account.clone());
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                name: "WSCF02-Backdrop".into(),
                initial_name: "WSCF02-Backdrop".into(),
                owner: profile,
                revision: 0,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(&world),
            display: Arc::clone(&world),
            viewer: photocraft_engine::worlds::Viewer { camera: coordinates::home(canvas), active_layer: 0, hidden_layers: 0, bookmarks: vec![], review: None },
            pending: 0,
            notice: None,
        });
        // Leave `app.world_render` without a prepared renderer or retained texture so `paint_inner`
        // returns `Ok(None)` with `presentation.texture.is_none()`.
        app.world_render.activation = scope.activation;
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let expected_canvas = Tokens::get(&ctx).canvas;
        assert_ne!(expected_canvas, egui::Color32::WHITE, "Pro theme tokens.canvas must not be pure white");

        let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(256.0, 256.0));
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(rect), ..Default::default() }, |ui| {
            paint(&mut app, ui, rect, &view, false);
        });
        out.textures_delta.clear();
        assert!(app.world_render.texture.is_none());

        fn collect_full_rect_fills(shape: &egui::Shape, rect: Rect, fills: &mut Vec<egui::Color32>) {
            match shape {
                egui::Shape::Rect(r) if (r.rect.width() - rect.width()).abs() < 1.0 && (r.rect.height() - rect.height()).abs() < 1.0 => {
                    fills.push(r.fill);
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect_full_rect_fills(s, rect, fills)),
                _ => {}
            }
        }
        let mut fills = Vec::new();
        for cs in &out.shapes {
            collect_full_rect_fills(&cs.shape, rect, &mut fills);
        }
        assert!(fills.contains(&expected_canvas), "WSCF-02: Ok(None) with no retained texture must fill with tokens.canvas, got {fills:?}");
        assert!(!fills.contains(&egui::Color32::WHITE), "WSCF-02: Ok(None) with no retained texture must NOT flash blinding Color32::WHITE, got {fills:?}");
    }

    #[test]
    fn skip24_02_live_tile_brush_ring_preserves_dabs_across_back_to_back_lod_shifts_lru_and_clears() {
        let (canvas, profile, scope) = test_scope();
        let all = photocraft_paint::presets::builtin();
        let mut b = photocraft_paint::presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = 24.0;
        let sb = photocraft_engine::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();

        let make_spec = |hex_n: u128, layer: u8, drawing: bool, pts: Vec<[f64; 2]>| -> LocalBrushDraftSpec {
            let id = scene::StrokeId::new(&format!("{hex_n:032x}")).unwrap();
            let stroke = scene::Stroke {
                id,
                canvas,
                owner: profile,
                revision: 0,
                layer,
                anchor: scene::RegionKey::default(),
                width: 24.0,
                color: Srgba { rgba: [0.9, 0.15, 0.15, 1.0] },
                erase: false,
                points: pts,
                brush: Some(Box::new(sb.clone())),
                samples: None,
                preserve_alpha: false,
            };
            LocalBrushDraftSpec { id, layer, drawing, stroke }
        };

        let mut ring = LiveTileBrushRing::default();
        let spec_a = make_spec(1, 0, true, vec![[20.0, 20.0], [120.0, 80.0]]);
        let spec_b = make_spec(2, 1, true, vec![[40.0, 100.0], [140.0, 140.0]]);
        let tile_94 = TileKey::new(94, 0, 0).unwrap();
        let tile_95 = TileKey::new(95, 0, 0).unwrap();

        // 1. Start stroke A at LOD 94.
        ring.sync(1, 94, std::slice::from_ref(&spec_a)).unwrap();
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.rebuild_count(), 1);
        assert!(ring.get_mut(spec_a.id).unwrap().raster_for_tile(tile_94).unwrap().is_some());

        // 2. Commit A -> start B rapidly: A stays alive in ring with zero rebuilds!
        let mut spec_a_retained = spec_a.clone();
        spec_a_retained.drawing = false;
        ring.sync(1, 94, &[spec_b.clone(), spec_a_retained.clone()]).unwrap();
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.rebuild_count(), 2, "starting B must not rebuild retained stroke A");
        assert_eq!(ring.ids_lru_to_mru(), vec![spec_a.id, spec_b.id]);

        // 3. Zoom to LOD+1 (95): ensure_lod re-targets in place, preserving committed_dabs with ZERO rebuilds!
        ring.sync(1, 95, &[spec_b.clone(), spec_a_retained.clone()]).unwrap();
        assert_eq!(ring.rebuild_count(), 2, "LOD+1 shift must use ensure_lod instead of LiveTileBrush::new");
        assert_eq!(ring.get(spec_a.id).unwrap().lod(), 95);
        assert_eq!(ring.get(spec_b.id).unwrap().lod(), 95);
        // Verify A's committed_dabs are genuinely intact by rasterizing at LOD 95 with zero new points!
        let a_live = ring.get_mut(spec_a.id).unwrap();
        a_live.sync_points(&[], None).unwrap();
        assert!(a_live.raster_for_tile(tile_95).unwrap().is_some(), "A's committed_dabs must survive LOD+1 shift");

        // 4. Pan/zoom back to LOD 94: still zero rebuilds and A still rasterizes cleanly!
        ring.sync(1, 94, &[spec_b.clone(), spec_a_retained.clone()]).unwrap();
        assert_eq!(ring.rebuild_count(), 2, "zooming back to LOD 94 must preserve committed_dabs with zero rebuilds");
        assert_eq!(ring.get(spec_a.id).unwrap().lod(), 94);
        assert!(ring.get_mut(spec_a.id).unwrap().raster_for_tile(tile_94).unwrap().is_some());

        // 5. Settled eviction: when A leaves local_brush_drafts, it is evicted cleanly.
        ring.sync(1, 94, std::slice::from_ref(&spec_b)).unwrap();
        assert_eq!(ring.len(), 1);
        assert!(ring.get(spec_a.id).is_none());
        assert!(ring.get(spec_b.id).is_some());

        // 6. Cap = 8 LRU eviction: insert S1..=S8, touch S1 to promote to MRU, insert S9 -> S2 (LRU) evicted!
        ring.clear();
        let specs: Vec<LocalBrushDraftSpec> = (10u128..=18u128).map(|n| make_spec(n, (n % 4) as u8, false, vec![[10.0, 10.0], [50.0, 50.0]])).collect();
        for spec in &specs[..LIVE_TILE_BRUSH_RING_CAP] {
            ring.upsert(1, 94, spec).unwrap();
        }
        assert_eq!(ring.len(), LIVE_TILE_BRUSH_RING_CAP);
        let rebuilds_before_touch = ring.rebuild_count();
        ring.upsert(1, 94, &specs[0]).unwrap();
        assert_eq!(ring.rebuild_count(), rebuilds_before_touch, "touching existing slot must not rebuild");
        assert_eq!(ring.ids_lru_to_mru().first().copied(), Some(specs[1].id), "S2 must now be LRU");
        assert_eq!(ring.ids_lru_to_mru().last().copied(), Some(specs[0].id), "S1 must now be MRU");
        ring.upsert(1, 94, &specs[LIVE_TILE_BRUSH_RING_CAP]).unwrap();
        assert_eq!(ring.len(), LIVE_TILE_BRUSH_RING_CAP);
        assert!(ring.get(specs[1].id).is_none(), "LRU slot S2 must be evicted on 9th insert");
        assert!(ring.get(specs[0].id).is_some(), "recently touched slot S1 must survive 9th insert");
        assert!(ring.get(specs[LIVE_TILE_BRUSH_RING_CAP].id).is_some(), "new slot S9 must be present");

        // 7. scope_gen bump clears all old entries cleanly (HIC-07).
        ring.sync(2, 94, &[]).unwrap();
        assert!(ring.is_empty());
        assert_eq!(ring.scope_gen(), 2);
        ring.upsert(2, 94, &spec_a).unwrap();
        assert_eq!(ring.len(), 1);
        ring.upsert(3, 94, &spec_b).unwrap();
        assert_eq!(ring.scope_gen(), 3);
        assert_eq!(ring.len(), 1);
        assert!(ring.get(spec_a.id).is_none(), "scope_gen bump must discard prior scope's ring slots");

        // 8. Undo barrier (`install_with_dirty` with SetStrokeVisible) and `reset_scope_presentation` clear the ring!
        let mut world = WorldState::new(canvas, profile, "RingUndo".into()).unwrap();
        world
            .apply(&scene::shared::AcceptedOp {
                revision: 1,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&"1".repeat(32)).unwrap(),
                    canvas,
                    author: profile,
                    device: scope.account.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: scene::shared::Edit::AddStroke { stroke: spec_a.stroke.clone() },
                },
            })
            .unwrap();
        let mut p = Presentation::default();
        let k1 = Key { scope: scope.clone(), revision: Revision::Live { canonical: 1, display: 1, pending: 0 } };
        p.install(WorldRenderer::new(&world).unwrap(), k1);
        p.live_tile_ring.upsert(1, 94, &spec_b).unwrap();
        assert_eq!(p.live_tile_ring.len(), 1);

        let mut undone = world.clone();
        undone
            .apply(&scene::shared::AcceptedOp {
                revision: 2,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&"2".repeat(32)).unwrap(),
                    canvas,
                    author: profile,
                    device: scope.account.device,
                    sequence: 2,
                    authority_epoch: 1,
                    action: scene::shared::Edit::SetStrokeVisible { stroke: spec_a.id, visible: false },
                },
            })
            .unwrap();
        let k2 = Key { scope, revision: Revision::Live { canonical: 2, display: 2, pending: 0 } };
        p.install_with_dirty(WorldRenderer::new(&undone).unwrap(), k2, SceneDirtyDelta::full_layers(1));
        assert!(p.live_tile_ring.is_empty(), "live undo barrier must clear LiveTileBrushRing");

        p.live_tile_ring.upsert(1, 94, &spec_b).unwrap();
        let mut blender_active = true;
        reset_scope_presentation(&mut blender_active, &mut p);
        assert!(p.live_tile_ring.is_empty(), "reset_scope_presentation must clear LiveTileBrushRing");
    }

    #[test]
    fn skip24_02_cpu_fallback_ring_renders_separate_and_overlapping_brushes_without_async_drop() {
        let (canvas, profile, scope) = test_scope();
        let all = photocraft_paint::presets::builtin();
        let mut b = photocraft_paint::presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = 24.0;
        let sb = photocraft_engine::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();

        let world = WorldState::new(canvas, profile, "RingCPU".into()).unwrap();
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let sk = ScopeKey::new(1, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr.set_scope(sk, Arc::clone(renderer.index()));

        let ctx = egui::Context::default();
        let pt = coordinates::point(&scene::RegionKey::default(), [0.0, 80.0]).unwrap();
        let view = Viewport { camera: coordinates::target(canvas, pt, 0, 1.0).unwrap(), width: 512, height: 256 };
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let target_lod = select_target_lod(&view, 1.0, mgr.budget().max_visible_tiles, None).unwrap();
        let tile_right = TileKey::new(target_lod, 0, 0).unwrap();
        let tile_left = TileKey::new(target_lod, -1, 0).unwrap();
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        let mut presenter = crate::komaphone_world_gpu::CpuTilePresenter::default();
        presenter.sync_scope(mgr.scope_gen(), mgr.canvas_scope_id());
        presenter.finish_initial_hold();
        let mut stats = crate::komaphone_world_gpu::Stats::default();

        // Stroke A (retained, layer 0, right tile) + Stroke B (active, layer 1, left tile) + Stroke C (overlapping A on layer 0, right tile).
        let make_stroke = |hex_ch: &str, layer: u8, color: [f32; 4], pts: Vec<[f64; 2]>| scene::Stroke {
            id: scene::StrokeId::new(&hex_ch.repeat(32)).unwrap(),
            canvas,
            owner: profile,
            revision: 0,
            layer,
            anchor: scene::RegionKey::default(),
            width: 24.0,
            color: Srgba { rgba: color },
            erase: false,
            points: pts,
            brush: Some(Box::new(sb.clone())),
            samples: None,
            preserve_alpha: false,
        };
        let sa = make_stroke("a", 0, [0.9, 0.1, 0.1, 1.0], vec![[40.0, 80.0], [160.0, 80.0]]);
        let sb_stroke = make_stroke("b", 1, [0.1, 0.2, 0.9, 1.0], vec![[-160.0, 80.0], [-40.0, 80.0]]);
        let sc = make_stroke("c", 0, [0.1, 0.85, 0.2, 1.0], vec![[80.0, 40.0], [80.0, 120.0]]);
        let previews = vec![
            SharedStroke { stroke: sa.clone(), device: scope.account.device, provenance: None, visible: true, created_revision: 1, changed_revision: 1 },
            SharedStroke { stroke: sb_stroke.clone(), device: scope.account.device, provenance: None, visible: true, created_revision: 2, changed_revision: 2 },
            SharedStroke { stroke: sc.clone(), device: scope.account.device, provenance: None, visible: true, created_revision: 3, changed_revision: 3 },
        ];
        let mut ltb_a = LiveTileBrush::new(&sa, target_lod).unwrap();
        let mut ltb_b = LiveTileBrush::new(&sb_stroke, target_lod).unwrap();
        let mut ltb_c = LiveTileBrush::new(&sc, target_lod).unwrap();
        let mut ring_refs: Vec<&mut LiveTileBrush> = vec![&mut ltb_c, &mut ltb_b, &mut ltb_a];
        let tex = present_cpu_fallback_with_ring(
            &ctx,
            &mut presenter,
            &mut mgr,
            &view,
            1.0,
            0,
            &stack,
            0,
            &previews,
            &mut ring_refs,
            None,
            None,
            &mut resolve,
            false,
            &mut stats,
        )
        .unwrap();
        assert!(tex.is_some());
        assert_eq!(stats.anim_pending_tiles, 0, "all ring brushes (separate & overlapping) must bypass async dynamic queue");
        assert!(ltb_a.get_prepared_tile(tile_right).is_some(), "retained ring brush A must prepare its tile");
        assert!(ltb_b.get_prepared_tile(tile_left).is_some(), "separate-layer ring brush B must prepare its tile");
        assert!(ltb_c.get_prepared_tile(tile_right).is_some(), "overlapping ring brush C must prepare its tile");
    }

    #[test]
    fn cow_event_log_forked_is_live_undo_or_hide_and_preparation_cross_chunk_boundaries() {
        let (canvas, profile, scope) = test_scope();
        let dev = scope.account.device;
        let mut world = WorldState::new(canvas, profile, "ForkedLogUI".into()).unwrap();
        let mut anchors: Vec<WorldState> = Vec::new();
        let mut stroke_ids: Vec<scene::StrokeId> = Vec::new();

        // Build >270 events and clone mid-stream at revs 250, 255, and 260 to force multiple fork-sealed CowEventLog chunks.
        for rev in 1u64..=265 {
            let sid = scene::StrokeId::new(&format!("{rev:032x}")).unwrap();
            stroke_ids.push(sid);
            world
                .apply(&scene::shared::AcceptedOp {
                    revision: rev,
                    op: scene::shared::WorldOp {
                        id: scene::shared::OpId::new(&format!("{rev:032x}")).unwrap(),
                        canvas,
                        author: profile,
                        device: dev,
                        sequence: rev,
                        authority_epoch: 1,
                        action: Edit::AddStroke {
                            stroke: scene::Stroke {
                                id: sid,
                                canvas,
                                owner: profile,
                                revision: 0,
                                layer: 0,
                                anchor: scene::RegionKey::default(),
                                width: 4.0,
                                color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                                erase: false,
                                points: vec![[rev as f64, 0.0], [rev as f64 + 2.0, 0.0]],
                                brush: None,
                                samples: None,
                                preserve_alpha: false,
                            },
                        },
                    },
                })
                .unwrap();
            if matches!(rev, 250 | 254 | 255 | 260) {
                anchors.push(world.clone());
            }
        }
        // `old_254` is at rev 254; `world` is at rev 265 across fork-sealed chunk boundaries at 254, 255, 256, 260.
        let old_254 = anchors[1].clone();
        assert!(!is_live_undo_or_hide(&old_254, &world), "pure stroke additions across forked chunks must not trigger undo barrier");

        // Append a SetStrokeVisible hide at rev 266 (after fork boundary 260) and verify detection across chunks!
        let mut with_hide = world.clone();
        with_hide
            .apply(&scene::shared::AcceptedOp {
                revision: 266,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&format!("{:032x}", 9999u128)).unwrap(),
                    canvas,
                    author: profile,
                    device: dev,
                    sequence: 266,
                    authority_epoch: 1,
                    action: Edit::SetStrokeVisible { stroke: stroke_ids[10], visible: false },
                },
            })
            .unwrap();
        assert!(is_live_undo_or_hide(&old_254, &with_hide), "SetStrokeVisible across multiple fork-sealed CowEventLog chunks must be detected");

        // Verify `preparation::same_history_prefix` crosses fork-sealed chunk boundaries cleanly.
        assert!(preparation::same_history_prefix(&old_254, &with_hide, 254, 16), "same_history_prefix must succeed across fork-sealed chunk boundaries");

        // Verify `preparation::compute_diverged_dirty_delta` handles mismatched fork chunk boundaries
        // (`old_div` forked at 254 + stroke at 262 vs `new_div` forked at 260 + different stroke at 262)
        // and returns targeted layer-0 dirty rects instead of falling back to full_all_layers!
        let mut old_div = anchors[2].clone(); // rev 255
        let mut new_div = anchors[2].clone(); // rev 255
        // Diverge at rev 257 after cloning at different offsets (255 vs 256) so chunk boundaries don't align!
        for rev in 256u64..=258 {
            let mk_op = |id_base: u128, x: f64| scene::shared::AcceptedOp {
                revision: rev,
                op: scene::shared::WorldOp {
                    id: scene::shared::OpId::new(&format!("{:032x}", id_base + u128::from(rev))).unwrap(),
                    canvas,
                    author: profile,
                    device: dev,
                    sequence: rev,
                    authority_epoch: 1,
                    action: Edit::AddStroke {
                        stroke: scene::Stroke {
                            id: scene::StrokeId::new(&format!("{:032x}", id_base + u128::from(rev))).unwrap(),
                            canvas,
                            owner: profile,
                            revision: 0,
                            layer: 0,
                            anchor: scene::RegionKey::default(),
                            width: 4.0,
                            color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                            erase: false,
                            points: vec![[x, 0.0], [x + 4.0, 0.0]],
                            brush: None,
                            samples: None,
                            preserve_alpha: false,
                        },
                    },
                },
            };
            if rev == 256 {
                let shared_ev = mk_op(50_000, 100.0);
                old_div.apply(&shared_ev).unwrap();
                let _hold_old = old_div.clone(); // seal old_div at 256
                new_div.apply(&shared_ev).unwrap();
            } else {
                old_div.apply(&mk_op(60_000, 200.0)).unwrap();
                new_div.apply(&mk_op(70_000, 400.0)).unwrap();
            }
        }
        let delta = preparation::compute_diverged_dirty_delta(&old_div, &new_div);
        assert_eq!(delta.full_layers, 0, "mismatched fork-sealed chunks must return targeted dirty rects, not full_all_layers");
        assert!(delta.affects_layer(0) && !delta.affects_layer(1));
    }

    #[test]
    fn skip24_02_collect_previews_monotonic_z_order_keeps_active_over_retained_even_when_active_uuid_is_smaller() {
        let (canvas, profile, scope) = test_scope();
        let all = photocraft_paint::presets::builtin();
        let mut b = photocraft_paint::presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = 32.0;
        let sb = photocraft_engine::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();

        let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        let mut world = WorldState::new(canvas, profile, "MonotonicZOrder".into()).unwrap();
        // Advance world revision to 5 so we also prove preview revisions exceed `world.revision + 1`.
        for rev in 1u64..=5 {
            world
                .apply(&scene::shared::AcceptedOp {
                    revision: rev,
                    op: scene::shared::WorldOp {
                        id: scene::shared::OpId::new(&format!("{rev:032x}")).unwrap(),
                        canvas,
                        author: profile,
                        device: scope.account.device,
                        sequence: rev,
                        authority_epoch: 1,
                        action: Edit::Rename { expected_revision: rev - 1, name: format!("Rev {rev}") },
                    },
                })
                .unwrap();
        }
        let world_arc = Arc::new(world);

        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.activation = scope.activation;
        app.session.worlds.account = Some(scope.account.clone());

        let mk_draft = |id_hex: &str, color: [f32; 4], pts: Vec<[f64; 2]>, drawing: bool| -> Box<super::super::Draft> {
            Box::new(super::super::Draft {
                id: scene::StrokeId::new(id_hex).unwrap(),
                account: scope.account.clone(),
                stroke: crate::komaphone_stroke_draft::DraftStroke {
                    viewport: view.clone(),
                    anchor: scene::RegionKey::default(),
                    points: pts,
                    width: 32.0,
                    color: Srgba { rgba: color },
                    erase: false,
                    warning: None,
                },
                brush: Some(Box::new(sb.clone())),
                preview_brush: None,
                samples: Vec::new(),
                layer: 0,
                preserve_alpha: false,
                start_time: 0.0,
                last_screen: [0.0, 0.0],
                last_tick_time: 0.0,
                drawing,
                submitted: !drawing,
            })
        };

        // Older retained red stroke A has a LARGER UUID (`ff...ff`) than newer active blue stroke B (`11...11`).
        let id_retained = "ff".repeat(16);
        let id_active = "11".repeat(16);
        let retained_a = mk_draft(&id_retained, [0.95, 0.05, 0.05, 1.0], vec![[-40.0, 0.0], [40.0, 0.0]], false);
        let active_b = mk_draft(&id_active, [0.05, 0.15, 0.95, 1.0], vec![[0.0, -40.0], [0.0, 40.0]], true);
        let sid_a = retained_a.id;
        let sid_b = active_b.id;
        assert!(sid_a > sid_b, "fixture must put larger UUID on older retained stroke");

        app.ui.world.retained_visual_drafts.push(super::super::RetainedVisualDraft { scope_gen: 1, draft: retained_a, retained_at: web_time::Instant::now() });
        app.ui.world.draft = Some(active_b);

        let (previews, local_specs) = collect_previews(&app, &view, false, Some(&world_arc));
        let prev_a = previews.iter().find(|p| p.stroke.id == sid_a).expect("retained preview A");
        let prev_b = previews.iter().find(|p| p.stroke.id == sid_b).expect("active preview B");
        assert!(
            prev_a.created_revision > world_arc.revision.saturating_add(1),
            "retained preview created_revision ({}) must exceed preview_base_rev ({})",
            prev_a.created_revision,
            world_arc.revision + 1
        );
        assert!(
            prev_b.created_revision > prev_a.created_revision,
            "active draft ({}) must have strictly higher created_revision than retained draft ({}) even when active.id < retained.id",
            prev_b.created_revision,
            prev_a.created_revision
        );
        assert_eq!(local_specs.len(), 2);
        assert_eq!(local_specs[0].id, sid_b);
        assert_eq!(local_specs[1].id, sid_a);

        // Verify CPU fallback multi-brush compositing using these exact `collect_previews` outputs
        // composites newer active blue `B` ON TOP OF older retained red `A`, and leaves `live_handoff` clean.
        let renderer = WorldRenderer::new(&world_arc).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let sk = ScopeKey::new(1, &scope.account.endpoint, profile.as_str(), scope.account.device.as_str(), canvas, None);
        mgr.set_scope(sk, Arc::clone(renderer.index()));
        let target_lod = select_target_lod(&view, 1.0, mgr.budget().max_visible_tiles, None).unwrap();
        let mut ltb_a = LiveTileBrush::new(&prev_a.stroke, target_lod).unwrap();
        let mut ltb_b = LiveTileBrush::new(&prev_b.stroke, target_lod).unwrap();
        let mut ring_refs: Vec<&mut LiveTileBrush> = vec![&mut ltb_b, &mut ltb_a];
        let visible = visible_tiles(&view, target_lod, mgr.budget().max_visible_tiles).unwrap();
        let dynamic_items = crate::komaphone_world_gpu::collect_dynamic_items(&mgr, &view, &previews, 0).unwrap();
        let local_meta = vec![
            CpuLocalBrushMeta { idx: 0, id: sid_b, layer: 0, noop_on_empty: false },
            CpuLocalBrushMeta { idx: 1, id: sid_a, layer: 0, noop_on_empty: false },
        ];
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };
        let scope_gen = mgr.scope_gen();
        let mut dst = Vec::new();
        let mut acc = CpuFallbackAccum::default();
        collect_cpu_layer_quads(
            &mut mgr,
            0,
            &visible,
            scope_gen,
            0,
            [0.0, 0.0, 1.0, 1.0],
            &dynamic_items,
            &previews,
            &local_meta,
            false,
            &mut ring_refs,
            None,
            &mut resolve,
            &mut dst,
            &mut acc,
        )
        .unwrap();

        // Tile (0, 0) origin is world (0, 0); physical pixel (TILE_APRON, TILE_APRON) is the exact overlap center (0, 0)!
        let center_tile = TileKey::new(target_lod, 0, 0).unwrap();
        let center_rect = center_tile.logical_rect();
        let center_quad = dst.iter().find(|(r, _, _)| *r == center_rect).expect("center tile quad");
        let side = scene::spatial::TILE_PHYSICAL as usize;
        let apron = scene::spatial::TILE_APRON as usize;
        let off = (apron * side + apron) * 4;
        let px = &center_quad.2[off..off + 4];
        assert!(px[2] > 200 && px[0] < 40 && px[3] > 200, "active blue B must composite ON TOP of retained red A despite B.id < A.id, got {px:?}");
        assert!(
            mgr.get_exact_live_layer_handoff(LayerTileKey::new(center_tile, 0)).is_none(),
            "multi-brush CPU composite must not write a single-stroke live_handoff entry"
        );
    }

    #[test]
    fn rsup07_preparing_overlay_applies_300ms_grace_with_retained_same_scope_texture_and_live_copy() {
        let (_, _, scope) = test_scope();
        let ctx = egui::Context::default();
        let tex = ctx.load_texture("rsup07-retained", egui::ColorImage::filled([4, 4], egui::Color32::from_rgb(80, 120, 200)), Default::default());
        let live_key = Key { scope: scope.clone(), revision: Revision::Live { canonical: 10, display: 10, pending: 0 } };
        let review_key = Key { scope: scope.clone(), revision: Revision::Review { end: 10, position: 10 } };

        // 1. Frame 0 during Review -> Live transition with valid same-scope retained texture: suppressed (< 300 ms).
        let mut p = Presentation {
            key: Some(live_key.clone()),
            texture: Some(tex.id()),
            texture_scope: Some(scope.clone()),
            can_render_current: false,
            preparing: true,
            preparing_since: Some(web_time::Instant::now()),
            ..Default::default()
        };
        assert!(!p.shows_preparing_overlay(), "Frame 0 with valid same-scope retained texture must not flash Preparing pill");

        // 2. Past 300 ms on Live transition: shows pill with accurate Live copy.
        p.preparing_since = Some(web_time::Instant::now() - std::time::Duration::from_millis(350));
        assert!(p.shows_preparing_overlay(), "Live transition past 300 ms should display overlay");
        assert_eq!(p.preparing_overlay_message(), "Returning to current canvas…");

        // 3. Same 300 ms grace on Review transition, with Review copy once >= 300 ms.
        p.key = Some(review_key);
        p.preparing_since = Some(web_time::Instant::now());
        assert!(!p.shows_preparing_overlay(), "Frame 0 Review transition with retained same-scope texture must suppress pill");
        p.preparing_since = Some(web_time::Instant::now() - std::time::Duration::from_millis(350));
        assert!(p.shows_preparing_overlay(), "Review transition past 300 ms should display overlay");
        assert_eq!(p.preparing_overlay_message(), "Preparing the selected canvas revision…");

        // 4. Post-scope GPU/CPU hold (GPU-AUD-01) with valid same-scope retained texture also uses 300 ms grace;
        //    cold open with no texture still shows immediately.
        p.key = Some(live_key);
        p.preparing = false;
        p.cpu_initial_hold_active = true;
        p.initial_hold_since = Some(web_time::Instant::now());
        assert!(!p.shows_preparing_overlay(), "post-scope hold < 300 ms with retained texture must not flash pill");
        p.initial_hold_since = Some(web_time::Instant::now() - std::time::Duration::from_millis(350));
        assert!(p.shows_preparing_overlay(), "post-scope hold >= 300 ms with retained texture should show pill");
        assert_eq!(p.preparing_overlay_message(), "Returning to current canvas…");

        p.texture = None;
        p.initial_hold_since = Some(web_time::Instant::now());
        assert!(p.shows_preparing_overlay(), "cold open without retained texture must still show immediately");
    }

    #[test]
    fn drop_gpu_resets_tile_manager_gpu_brush_active_and_inflight() {
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let tile = TileKey::new(94, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);
        let sg = mgr.scope_gen();
        mgr.set_gpu_brush_active(true);
        mgr.mark_gpu_tile_inflight(lkey, sg, 1);
        assert!(mgr.is_gpu_brush_active());
        assert!(mgr.is_gpu_tile_inflight(lkey));

        let mut p = Presentation { tile_manager: Some(mgr), ..Default::default() };
        p.stats.gpu_brush_active = true;
        p.stats.gpu_brush_vram_bytes = 64 * 1024;
        p.stats.gpu_pages = 2;

        p.drop_gpu();

        let mgr = p.tile_manager.as_ref().expect("tile manager preserved");
        assert!(!mgr.is_gpu_brush_active(), "Presentation::drop_gpu must reset mgr.set_gpu_brush_active(false)");
        assert!(!mgr.is_gpu_tile_inflight(lkey), "Presentation::drop_gpu must clear gpu_inflight marks");
        assert!(!p.stats.gpu_brush_active);
        assert_eq!(p.stats.gpu_brush_vram_bytes, 0);
        assert_eq!(p.stats.gpu_pages, 0);
    }
}
