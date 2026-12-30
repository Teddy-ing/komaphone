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
    live_tile: Option<Box<(scene::StrokeId, LiveTileBrush)>>,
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
        self.output.clear();
        self.texture = None;
        self.stats.gpu_pages = 0;
        self.stats.tile_array_bytes = 0;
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

    pub(crate) fn shows_preparing_overlay(&self) -> bool {
        if self.cpu_initial_hold_active {
            return true;
        }
        if !self.preparing {
            return false;
        }
        // EW-20: never flash the "Preparing…" pill during Live drawing when a valid canvas is already renderable.
        if self.can_render_current && self.key.as_ref().is_some_and(|k| matches!(k.revision, Revision::Live { .. })) {
            return false;
        }
        !self.can_render_current || self.preparing_since.is_some_and(|since| since.elapsed() >= std::time::Duration::from_millis(300))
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
                    gpu.clear_live_blend_handoff();
                    gpu.clear_all_dynamic_slots();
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
        || (old.revision > old.base_revision()
            && old
                .events_after(old.revision - 1, 1)
                .ok()
                .zip(new.events_after(old.revision - 1, 1).ok())
                .is_some_and(|(a, b)| a.len() == 1 && b.len() == 1 && a == b));
    if prefix_matches
        && new.base_revision() == old.base_revision()
        && delta > 0
        && delta <= 64
        && let Ok(events) = new.events_after(old.revision, delta as usize)
    {
        return events.iter().any(|ev| matches!(ev.op.action, Edit::SetStrokeVisible { .. } | Edit::SetMediaVisible { .. } | Edit::SetPatchVisible { .. }));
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
        let message = if show_preparing { "Preparing the selected canvas revision…" } else { "Loading shared media…" };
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
    p.live_tile = None;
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
    if p.preparing
        && p.can_render_current
        && matches!(key.revision, Revision::Review { .. })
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
    if cursor.is_some() && !active.canonical.has_full_history() {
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
    let (previews, local_brush_draft) = collect_previews(app, view, cursor.is_some(), rendered_world);
    let density = ui.ctx().pixels_per_point();
    let target_lod = match p.gpu.as_ref() {
        Some(gpu) => gpu.target_lod(view, density)?,
        None => select_target_lod(view, density, budget.max_visible_tiles, p.cpu_presenter.last_lod()).map_err(|e| e.to_string())?,
    };
    p.last_view_lod = Some((view.clone(), target_lod));

    let (stack, active_layer, active_overlay) = build_layer_stack_and_overlay(app, ui, view, p, active_canvas_id, active_hidden_layers, cursor, density);
    sync_local_brush_draft(p, view, target_lod, local_brush_draft)?;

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
        let live_arg = p.live_tile.as_deref_mut().map(|(_, lb)| lb);
        match gpu.present_interactive_layers(
            mgr,
            InteractivePresentParams {
                view,
                density,
                elapsed_ms,
                stack: &stack,
                active_layer,
                previews: &previews,
                live_tile_brush: live_arg,
                live_blend: live_blend_input,
                overlay: overlay_ref,
                retain_stale_for_review,
            },
            &mut resolve_media,
        ) {
            Ok(tex) => {
                p.stats = gpu.stats.clone();
                if gpu.is_holding_cold_open() {
                    p.cpu_initial_hold_active = true;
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
        tex
    } else {
        if let Some(fault) = mid_frame_fault {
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
        match present_cpu_fallback(
            ui.ctx(),
            &mut p.cpu_presenter,
            mgr,
            view,
            density,
            elapsed_ms,
            &stack,
            active_layer,
            &previews,
            p.live_tile.as_deref_mut().map(|(_, lb)| lb),
            live_blend_input,
            overlay_ref,
            &mut resolve_media,
            retain_stale_for_review,
            &mut p.stats,
        )? {
            Some(tex) => {
                p.cpu_initial_hold_active = false;
                tex
            }
            None => {
                p.cpu_initial_hold_active = true;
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
    if p.ready.as_ref() == Some(&key) && !p.stats.is_refining && p.stats.anim_pending_tiles == 0 {
        crate::world_probe::rendered(app, ui, rect, view, &previews);
    }
    let gpu_budget_throttled = p.gpu.as_ref().is_some_and(|gpu| gpu.has_throttled_gpu_work());
    let hold_deadline = min_opt_duration(p.gpu.as_ref().and_then(|gpu| gpu.review_hold_remaining()), p.cpu_presenter.review_hold_remaining());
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
) -> (Vec<SharedStroke>, Option<(scene::StrokeId, bool, scene::Stroke)>) {
    let mut previews = Vec::new();
    let mut local_brush_draft = None;
    if in_review {
        return (previews, local_brush_draft);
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
            local_brush_draft = Some((draft.id, draft.drawing, draft_stroke.clone()));
        }
        if seen_ids.insert(draft.id) {
            previews.push(SharedStroke {
                stroke: draft_stroke,
                device: draft.account.device,
                provenance: None,
                visible: true,
                created_revision: 0,
                changed_revision: 0,
            });
        }
    }
    for entry in &app.ui.world.retained_visual_drafts {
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
        if local_brush_draft.is_none() && draft_stroke.brush.is_some() {
            local_brush_draft = Some((draft.id, false, draft_stroke.clone()));
        }
        if seen_ids.insert(draft.id) {
            previews.push(SharedStroke {
                stroke: draft_stroke,
                device: draft.account.device,
                provenance: None,
                visible: true,
                created_revision: 0,
                changed_revision: 0,
            });
        }
    }
    (previews, local_brush_draft)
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

fn sync_local_brush_draft(
    p: &mut Presentation,
    view: &Viewport,
    target_lod: u8,
    local_brush_draft: Option<(scene::StrokeId, bool, scene::Stroke)>,
) -> Result<(), String> {
    p.smoothing_string = None;
    if let Some((draft_id, drawing, draft_stroke)) = local_brush_draft {
        let reuse = p.live_tile.as_deref().is_some_and(|(id, live)| *id == draft_id && live.lod() == target_lod);
        if reuse {
            if let Some((_, live)) = p.live_tile.as_deref_mut() {
                live.sync_points(&draft_stroke.points, draft_stroke.samples.as_deref()).map_err(|e| e.to_string())?;
            }
        } else {
            let live = LiveTileBrush::new(&draft_stroke, target_lod).map_err(|e| e.to_string())?;
            p.live_tile = Some(Box::new((draft_id, live)));
        }
        if let Some((_, live)) = p.live_tile.as_deref()
            && drawing
            && draft_stroke.brush.as_deref().and_then(|b| b.smoothing.as_ref()).is_some_and(|sm| sm.pulled_string)
        {
            p.smoothing_string = live.smoothing_string(view);
        }
    } else {
        p.live_tile = None;
    }
    Ok(())
}

type OwnedCpuLayerQuad = (WorldRect, [f32; 4], Arc<Vec<u8>>);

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
    live_id: Option<scene::StrokeId>,
    local_noop_on_empty: bool,
    skip_disk_fallback: bool,
    live_tile_brush: &mut Option<&mut LiveTileBrush>,
    live_blend: Option<crate::komaphone_world_gpu::LiveBlendInput<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    dst: &mut Vec<OwnedCpuLayerQuad>,
    acc: &mut CpuFallbackAccum,
) -> Result<(), String> {
    let layer_seq = mgr.layer_edit_seq(layer_id);
    let mut live_blend_tiles = Vec::new();
    for &tile in visible {
        let phys = tile.physical_rect();
        let lkey = LayerTileKey::new(tile, layer_id);
        if live_blend.is_some_and(|lb| lb.preview.layer == layer_id && lb.total_dirty.intersects(&phys)) {
            acc.has_any_local_brush = true;
            live_blend_tiles.push(tile);
            continue;
        }
        let has_peer_or_anim = dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == layer_id && live_id != Some(*sid) && r.intersects(&phys))
            || dynamic_items.anim_media.iter().any(|(l, r, _)| *l == layer_id && r.intersects(&phys));
        let has_local_brush =
            live_id.is_some_and(|lsid| dynamic_items.previews.iter().any(|(l, r, (sid, _))| *l == layer_id && *sid == lsid && r.intersects(&phys)));
        if has_local_brush
            && let Some(lsid) = live_id
            && !(local_noop_on_empty && !has_peer_or_anim && mgr.is_layer_tile_empty(lkey) && mgr.get_live_blend_layer_handoff(lkey).is_none())
        {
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
                lsid,
                live_tile_brush,
                resolve_media,
                dst,
                acc,
            )?;
            continue;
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
    lsid: scene::StrokeId,
    live_tile_brush: &mut Option<&mut LiveTileBrush>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    dst: &mut Vec<OwnedCpuLayerQuad>,
    acc: &mut CpuFallbackAccum,
) -> Result<(), String> {
    let lkey = LayerTileKey::new(tile, layer_id);
    let phys = tile.physical_rect();
    let live_r = match live_tile_brush.as_deref_mut() {
        Some(lb) => {
            lb.ensure_lod(tile.lod);
            lb.raster_for_tile(tile).map_err(|e| e.to_string())?.map(|(_, r)| (lsid, r))
        }
        None => None,
    };
    let has_anim = dynamic_items.anim_media.iter().any(|(l, r, _)| *l == layer_id && r.intersects(&phys));
    let bg_sig =
        if has_anim { crate::komaphone_world_gpu::compute_bg_anim_layer_tile_sig(scope_gen, layer_seq, layer_id, Some(lsid), phys, dynamic_items) } else { 0 };
    let batch = mgr
        .render_live_layer_tiles_nonblocking(layer_id, &[(tile, bg_sig, has_anim, live_r)], lsid, elapsed_ms, previews, resolve_media)
        .map_err(|e| e.to_string())?;
    if let Some((_, res)) = batch.into_iter().next() {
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
            if !res.used_stale_base && !stale_anim && res.pending_assets.is_empty() {
                mgr.record_live_layer_handoff(lkey, lsid, layer_seq, Arc::clone(&rgba8));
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
    mut live_tile_brush: Option<&mut LiveTileBrush>,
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
        && live_tile_brush.is_none()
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

    let live_id = live_tile_brush.as_deref().map(LiveTileBrush::stroke_id);
    let local_brush_layer = live_id.and_then(|lsid| previews.iter().find(|p| p.visible && p.stroke.id == lsid).map(|p| p.stroke.layer));
    let local_noop_on_empty = live_id.zip(local_brush_layer).is_some_and(|(lsid, lbl)| {
        previews.iter().find(|p| p.visible && p.stroke.id == lsid).is_some_and(|p| p.stroke.erase || p.stroke.preserve_alpha)
            || stack.layers.get(usize::from(lbl)).is_some_and(|l| l.lock_alpha)
    });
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
            || local_brush_layer == Some(layer_id)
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
                live_id,
                local_noop_on_empty && local_brush_layer == Some(layer_id),
                allow_initial_hold,
                &mut live_tile_brush,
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

    if let Some(lsid) = live_id {
        let peer_only: Vec<SharedStroke> = previews.iter().filter(|p| p.stroke.id != lsid).cloned().collect();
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
        is_refining: pending > 0 || (retain_stale_for_review && incomplete),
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
}
