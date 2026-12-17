use super::{PhotocraftApp, Rect, Tokens, Viewport, scene};
use photocraft_engine::{
    scene::{
        shared::{
            Edit, PatchAssetRole, SharedStroke, WorldState,
            media::{AssetHash, MediaFrame},
        },
        spatial::{WorldRect, select_target_lod, visible_tiles},
    },
    world_blender::{AsyncWorldBlender, LiveBlendSnapshot},
    world_brush::LiveTileBrush,
    world_media::{WorldRenderer, decode_frame},
    world_tiles::{GrayFrame, RgbaFrame, ScopeKey, TileBudget, WorldTileManager},
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

static NEXT_LIVE_BLEND_ID: AtomicU64 = AtomicU64::new(1);

pub(super) struct ActiveBlender {
    pub(super) id: u64,
    pub(super) account: photocraft_engine::worlds::Account,
    pub(super) canvas: scene::CanvasId,
    pub(super) worker: AsyncWorldBlender,
    pub(super) start_time: f64,
    pub(super) latest_preview: Option<Arc<LiveBlendSnapshot>>,
    pub(super) finish_requested: bool,
}

impl ActiveBlender {
    pub(super) fn new(account: photocraft_engine::worlds::Account, canvas: scene::CanvasId, worker: AsyncWorldBlender, start_time: f64) -> Self {
        let id = NEXT_LIVE_BLEND_ID.fetch_add(1, Ordering::Relaxed);
        Self { id, account, canvas, worker, start_time, latest_preview: None, finish_requested: false }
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
use preparation::{Key, Revision, Scope, Worker, accumulate_dirty_rects, merge_dirty_rects};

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
    live_tile: Option<Box<(scene::StrokeId, LiveTileBrush)>>,
    pub(super) live_blender: Option<Box<ActiveBlender>>,
    smoothing_string: Option<([f64; 2], [f64; 2])>,
    pending_dirty_rects: Option<Option<Vec<WorldRect>>>,
    pub render_ms: f64,
    pub preparing: bool,
    preparing_since: Option<web_time::Instant>,
    pub(crate) can_render_current: bool,
    pub rendered_revision: Option<u64>,
    pub stats: crate::komaphone_world_gpu::Stats,
}

impl Presentation {
    #[cfg(test)]
    pub(crate) fn has_live_blender(&self) -> bool {
        self.live_blender.is_some()
    }

    pub(crate) fn clear_live_blender(&mut self) {
        if let Some(blender) = self.live_blender.take() {
            blender.worker.cancel();
        }
    }

    pub(super) fn tile_manager_scope_gen(&self) -> u64 {
        self.tile_manager.as_ref().map_or(0, WorldTileManager::scope_gen)
    }

    pub(super) fn rendered_scene_contains_stroke(&self, canvas: scene::CanvasId, id: scene::StrokeId) -> bool {
        self.renderer.as_ref().is_some_and(|r| r.world().canvas == canvas && r.world().strokes.contains_key(&id))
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
        if let Some(mgr) = self.tile_manager.as_mut() {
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
        self.preparing && (!self.can_render_current || self.preparing_since.is_some_and(|since| since.elapsed() >= std::time::Duration::from_millis(300)))
    }

    #[cfg(test)]
    pub(crate) fn gpu_held_review_frames(&self) -> u32 {
        self.gpu.as_deref().map_or(0, crate::komaphone_world_gpu::WorldGpu::held_review_frames)
    }

    fn accumulate_pending_dirty(&mut self, dirty_rects: Option<Vec<WorldRect>>) {
        accumulate_dirty_rects(&mut self.pending_dirty_rects, dirty_rects);
    }

    fn take_merged_pending_dirty(&mut self, dirty_rects: Option<Vec<WorldRect>>) -> Option<Vec<WorldRect>> {
        match self.pending_dirty_rects.take() {
            None => dirty_rects,
            Some(existing) => merge_dirty_rects(existing, dirty_rects),
        }
    }

    fn poll_worker(&mut self, wanted: &Key) {
        while let Some(completed) = self.worker.as_ref().and_then(Worker::take) {
            if completed.key.scope != wanted.scope {
                continue;
            }
            if completed.key == *wanted || completed.key.may_show_before(wanted) {
                self.preparing = completed.key != *wanted;
                if !self.preparing {
                    self.preparing_since = None;
                }
                match completed.result {
                    Ok(renderer) => {
                        self.install_with_dirty(renderer, completed.key, completed.dirty_rects);
                    }
                    Err(error) => {
                        self.prepare_error = Some(error);
                    }
                }
            } else if completed.result.is_ok() {
                // Preserve valid dirty-rect metadata on non-`may_show_before` results in the
                // same scope so the next installed frame invalidates every touched tile.
                self.accumulate_pending_dirty(completed.dirty_rects);
            }
        }
    }

    fn request_if_needed(&mut self, wanted: &Key, source: impl FnOnce() -> Arc<WorldState>) -> Result<(), String> {
        if self.key.as_ref() != Some(wanted) {
            self.worker.as_ref().ok_or_else(|| "Canvas preparation worker unavailable".to_owned())?.request(wanted.clone(), source())?;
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
        self.install_with_dirty(renderer, key, None);
    }

    fn install_with_dirty(&mut self, renderer: WorldRenderer, key: Key, dirty_rects: Option<Vec<WorldRect>>) {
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
                let effective_dirty = self.take_merged_pending_dirty(dirty_rects);
                let edit_seq = if let Some(mgr) = self.tile_manager.as_mut() {
                    mgr.update_scene(Arc::clone(renderer.index()), effective_dirty.as_deref());
                    mgr.edit_seq()
                } else {
                    0
                };
                if trigger_undo_barrier
                    && edit_seq != 0
                    && let Some(gpu) = self.gpu.as_mut()
                {
                    gpu.begin_undo_barrier(edit_seq);
                }
            } else {
                self.pending_dirty_rects = None;
                if let Some(mgr) = self.tile_manager.as_mut() {
                    mgr.set_scope(scope_key, Arc::clone(renderer.index()));
                }
            }
        } else if same_scope {
            self.accumulate_pending_dirty(dirty_rects);
        } else {
            self.pending_dirty_rects = None;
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
    if new.base_revision() == old.base_revision()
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

pub(super) fn paint(app: &mut PhotocraftApp, ui: &egui::Ui, rect: Rect, view: &Viewport) {
    prune(app);
    let mut presentation = std::mem::take(&mut app.world_render);
    let start = web_time::Instant::now();
    let result = paint_inner(app, ui, rect, view, &mut presentation);
    presentation.render_ms = start.elapsed().as_secs_f64() * 1000.0;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, egui::Color32::WHITE);
    match result {
        Ok(Some(texture)) => {
            presentation.texture = Some(texture);
            painter.image(texture, rect, Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
        }
        Ok(None) => {}
        Err(error) => {
            app.ui.world.message = Some(error);
            if presentation.can_render_current
                && let Some(texture) = presentation.texture
            {
                painter.image(texture, rect, Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
            }
        }
    }
    paint_overlays(app, ui, &painter, rect, view, &presentation);
    app.world_render = presentation;
}

fn paint_overlays(app: &mut PhotocraftApp, ui: &egui::Ui, painter: &egui::Painter, rect: Rect, view: &Viewport, presentation: &Presentation) {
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
    for peer in &app.session.worlds.peers {
        if peer.camera.canvas != view.camera.canvas || app.session.worlds.account.as_ref().is_some_and(|account| account.device == peer.device) {
            continue;
        }
        if let Some(cursor) = peer.cursor
            && let Ok([x, y]) = scene::coordinates::point_to_screen(view, cursor)
        {
            let position = rect.min + egui::vec2(x as f32, y as f32);
            if rect.contains(position) {
                painter.circle_stroke(position, 5.0, egui::Stroke::new(1.5, tokens.accent));
                app.world_probe.obscured(Rect::from_center_size(position, egui::vec2(16.0, 16.0)));
                if app.ui.world.show_peer_labels {
                    let label = super::panels::display_name(app, peer.profile);
                    let label = painter.layout_no_wrap(label.to_owned(), egui::FontId::proportional(12.0), tokens.text);
                    let pad = 4.0;
                    let mut at = position + egui::vec2(8.0, -8.0 - label.size().y);
                    let min_x = rect.left() + pad + 3.0;
                    let max_x = (rect.right() - pad - 3.0 - label.size().x).max(min_x);
                    let min_y = rect.top() + pad + 3.0;
                    let max_y = (rect.bottom() - pad - 3.0 - label.size().y).max(min_y);
                    at.x = at.x.clamp(min_x, max_x);
                    at.y = at.y.clamp(min_y, max_y);
                    let backing = Rect::from_min_size(at, label.size()).expand(3.0);
                    app.world_probe.obscured(backing);
                    painter.rect_filled(backing, 3.0, tokens.card);
                    painter.rect_stroke(backing, 3.0, egui::Stroke::new(1.0, tokens.card_border), egui::StrokeKind::Inside);
                    painter.galley(at, label, tokens.text);
                }
            }
        }
    }
    for ind in super::offscreen_peer_indicators(app, ui.ctx(), rect, view) {
        let radius = ind.pill_rect.height() * 0.5;
        painter.rect_filled(ind.pill_rect, radius, tokens.card);
        painter.rect_stroke(ind.pill_rect, radius, egui::Stroke::new(1.0, tokens.accent), egui::StrokeKind::Inside);
        let dot_pos = egui::pos2(ind.pill_rect.left() + 9.0, ind.pill_rect.center().y);
        painter.circle_filled(dot_pos, 3.5, tokens.accent);
        let text_pos = egui::pos2(ind.pill_rect.left() + 16.0, ind.pill_rect.center().y);
        painter.text(text_pos, egui::Align2::LEFT_CENTER, &ind.name, egui::FontId::proportional(11.5), tokens.text);
        let arrow_center = egui::pos2(ind.pill_rect.right() - 10.0, ind.pill_rect.center().y);
        let perp = egui::vec2(-ind.dir.y, ind.dir.x);
        let tip = arrow_center + ind.dir * 4.5;
        let base = arrow_center - ind.dir * 3.0;
        painter.add(egui::Shape::convex_polygon(vec![tip, base + perp * 3.5, base - perp * 3.5], tokens.accent, egui::Stroke::NONE));
        crate::komaphone_workspace::remember_rect(ui.ctx(), rect, &format!("world.peer.indicator.{}", ind.device.as_str()), ind.pill_rect);
        app.world_probe.obscured(ind.pill_rect);
    }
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
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(80));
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
    p.live_tile = None;
    p.live_blender = None;
    *blender_active = false;
    p.smoothing_string = None;
    p.ready = None;
    p.rendered_revision = None;
    p.preparing_since = None;
    p.can_render_current = false;
    p.pending_dirty_rects = None;
    p.stats = Default::default();
}

fn ensure_gpu_initialized(app: &PhotocraftApp, p: &mut Presentation) -> Result<(), String> {
    if p.gpu.is_none()
        && let Some(rs) = app.gpu_render_state.as_ref()
    {
        let health = app
            .window_device
            .as_ref()
            .map(|(_, health)| health.clone())
            .or_else(|| app.gpu_health())
            .ok_or_else(|| "The shared canvas GPU is unavailable".to_owned())?;
        p.output.clear();
        p.gpu = Some(Box::new(crate::komaphone_world_gpu::WorldGpu::new(rs, health.clone())?));
        p.health = Some(health);
    }
    Ok(())
}

fn paint_inner(app: &mut PhotocraftApp, ui: &egui::Ui, rect: Rect, view: &Viewport, p: &mut Presentation) -> Result<Option<egui::TextureId>, String> {
    let active = app.session.worlds.active.as_ref().ok_or_else(|| "Open a shared canvas".to_owned())?;
    let active_canvas_id = active.info.canvas;
    let active_hidden_layers = active.viewer.hidden_layers;
    let account = app.session.worlds.account.clone().ok_or_else(|| "Connect to this canvas's account".to_owned())?;
    let interval = active.viewer.review.as_ref().and_then(|r| r.interval.as_ref());
    let cursor = interval.map(|interval| interval.position);
    let review_end = interval.map(|interval| interval.end_inclusive);
    let revision = interval.map_or_else(
        || Revision::Live { canonical: active.canonical.revision, display: active.display.revision, pending: active.pending },
        |interval| Revision::Review { end: interval.end_inclusive, position: interval.position },
    );
    let key = Key { scope: Scope { activation: app.session.worlds.activation, account, canvas: active_canvas_id }, revision };

    if p.key.as_ref().is_some_and(|previous| previous.scope != key.scope) {
        reset_scope_presentation(&mut app.ui.world.blender_active, p);
    }
    if p.worker.is_none() {
        p.worker = Some(Worker::start()?);
    }
    if cursor.is_some() && !active.canonical.has_full_history() {
        // Wait for `world_ensure_full_history` to load/backfill events `1..=base_revision` instead
        // of queuing a `replay_to` job that would fail with a checkpoint error.
        p.prepare_error = None;
        if app.session.worlds.world_history_loading(active_canvas_id) {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
        }
        return Ok(None);
    }
    // Always drain completed worker results BEFORE computing/issuing the next request so
    // unconsumed dirty rects are merged and absorbed in order.
    p.poll_worker(&key);
    p.request_if_needed(&key, || if cursor.is_some() { Arc::clone(&active.canonical) } else { Arc::clone(&active.display) })?;
    if let Some(error) = &p.prepare_error {
        return Err(error.clone());
    }
    if p.preparing {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    p.can_render_current = p.can_render(&key);
    if !p.can_render_current {
        return Ok(None);
    }

    // Lazily initialize GPU presenter when `gpu_render_state` is present; otherwise use CPU tile fallback.
    ensure_gpu_initialized(app, p)?;
    if let Some(fault) = p.health.as_ref().and_then(photocraft_gpu::DeviceHealth::fault) {
        p.output.clear();
        return Err(fault.to_string());
    }

    let budget = p.gpu.as_ref().map_or_else(TileBudget::conservative, |g| g.budget());
    if p.tile_manager.is_none() {
        let mut mgr = WorldTileManager::new(budget, app.services.komaphone_tile_cache_dir.clone());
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
        p.pending_dirty_rects = None;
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
            && let Ok(Some(bytes)) = app.session.worlds.assets.bytes(frame)
            && let Ok(decoded) = decode_frame(frame, &bytes)
        {
            mgr.register_media_frame(frame.hash, Arc::new(RgbaFrame::from(decoded)));
        }
    }

    let rendered_world = p.renderer.as_ref().map(WorldRenderer::world);
    let (previews, local_brush_draft) = collect_previews(app, view, cursor.is_some(), rendered_world);
    let density = ui.ctx().pixels_per_point();
    let target_lod = match p.gpu.as_ref() {
        Some(gpu) => gpu.target_lod(view, density)?,
        None => select_target_lod(view, density, budget.max_visible_tiles, None).map_err(|e| e.to_string())?,
    };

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

    if let Some(blender) = p.live_blender.as_deref_mut()
        && let Some(err) = blender.poll()
    {
        app.ui.world.message = Some(err);
    }
    let retain_stale_for_review = review_end.is_some();
    let live_blend_input = if cursor.is_none()
        && let Some(blender) = p.live_blender.as_deref()
        && app.session.worlds.account.as_ref() == Some(&blender.account)
        && blender.canvas == view.camera.canvas
    {
        blender.live_blend_input()
    } else {
        None
    };

    let mut resolve_media = |frame: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> {
        let Some(bytes) = app.session.worlds.assets.bytes(frame)? else {
            return Ok(None);
        };
        let decoded = decode_frame(frame, &bytes)?;
        Ok(Some(Arc::new(RgbaFrame::from(decoded))))
    };

    let texture = if let Some(gpu) = p.gpu.as_mut() {
        let live_arg = p.live_tile.as_deref_mut().map(|(_, lb)| lb);
        let tex = gpu.present_interactive_with_blend(
            mgr,
            view,
            density,
            elapsed_ms,
            &previews,
            live_arg,
            live_blend_input,
            &mut resolve_media,
            retain_stale_for_review,
        )?;
        p.stats = gpu.stats.clone();
        tex
    } else {
        present_cpu_fallback(
            ui.ctx(),
            &mut p.cpu_presenter,
            mgr,
            view,
            density,
            elapsed_ms,
            &previews,
            p.live_tile.as_deref_mut().map(|(_, lb)| lb),
            live_blend_input,
            &mut resolve_media,
            retain_stale_for_review,
            &mut p.stats,
        )?
    };

    if let Some(la_view) = lookahead_view
        && !p.stats.is_refining
        && let Ok(la_lod) = select_target_lod(&la_view, density, budget.max_visible_tiles, None)
        && let Ok(la_tiles) = visible_tiles(&la_view, la_lod, budget.max_visible_tiles)
    {
        mgr.schedule_view(&la_view, la_lod, &la_tiles, &[]);
    }

    // Ordinary live browsing may show temporary fallback while tiles settle.
    // Pixel evidence binds ONLY the exact pinned scene once all target & animated tiles have settled.
    if p.ready.as_ref() == Some(&key) && !p.stats.is_refining && p.stats.anim_pending_tiles == 0 {
        crate::world_probe::rendered(app, ui, rect, view, &previews);
    }
    if p.stats.is_refining || p.stats.anim_pending_tiles > 0 {
        ui.ctx().request_repaint();
    } else if p.stats.pending_assets > 0 {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    } else if animated || !previews.is_empty() || p.live_blender.is_some() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    Ok(Some(texture))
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
    let active = app.session.worlds.active.as_ref().filter(|a| a.info.canvas == view.camera.canvas);
    let is_committed = |id: &scene::StrokeId| active.is_some_and(|a| a.display.strokes.contains_key(id) || a.canonical.strokes.contains_key(id));
    let is_rendered = |id: &scene::StrokeId| rendered_world.is_some_and(|w| w.canvas == view.camera.canvas && w.strokes.contains_key(id));
    let local_draft_id = app
        .ui
        .world
        .draft
        .as_ref()
        .filter(|d| app.session.worlds.account.as_ref() == Some(&d.account) && d.stroke.viewport.camera.canvas == view.camera.canvas)
        .map(|d| d.id);
    let mut seen_ids = std::collections::BTreeSet::new();
    for peer in &app.session.worlds.peers {
        if peer.camera.canvas != view.camera.canvas || app.session.worlds.account.as_ref().is_some_and(|a| a.device == peer.device) {
            continue;
        }
        if let Some(style) = &peer.stroke
            && !peer.preview.is_empty()
            && local_draft_id != Some(style.id)
            && !is_committed(&style.id)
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
            || app.session.worlds.account.as_ref().is_some_and(|a| a.device == *device)
            || now.saturating_duration_since(retained.last_seen) >= std::time::Duration::from_secs(5)
            || local_draft_id == Some(*stroke_id)
            || is_committed(stroke_id)
            || !seen_ids.insert(*stroke_id)
        {
            continue;
        }
        previews.push(retained.stroke.clone());
    }
    if let Some(draft) = &app.ui.world.draft
        && app.session.worlds.account.as_ref() == Some(&draft.account)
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
        if app.session.worlds.account.as_ref() != Some(&draft.account) || draft.stroke.viewport.camera.canvas != view.camera.canvas || is_rendered(&draft.id) {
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
fn present_cpu_fallback(
    ctx: &egui::Context,
    presenter: &mut crate::komaphone_world_gpu::CpuTilePresenter,
    mgr: &mut WorldTileManager,
    view: &Viewport,
    density: f32,
    elapsed_ms: u64,
    previews: &[SharedStroke],
    mut live_tile_brush: Option<&mut LiveTileBrush>,
    live_blend: Option<crate::komaphone_world_gpu::LiveBlendInput<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> photocraft_engine::Result<Option<Arc<RgbaFrame>>>,
    retain_stale_for_review: bool,
    stats: &mut crate::komaphone_world_gpu::Stats,
) -> Result<egui::TextureId, String> {
    let _ = mgr.poll_completed();
    let budget = mgr.budget();
    let scope_gen = mgr.scope_gen();
    let edit_seq = mgr.edit_seq();
    let target_lod = select_target_lod(view, density, budget.max_visible_tiles, None).map_err(|e| e.to_string())?;
    let visible = visible_tiles(view, target_lod, budget.max_visible_tiles).map_err(|e| e.to_string())?;
    preregister_cpu_anim_frames(mgr, view, elapsed_ms, resolve_media)?;
    let dynamic_items = crate::komaphone_world_gpu::collect_dynamic_items(mgr, view, previews, elapsed_ms)?;
    let preview_rects = crate::komaphone_world_gpu::collect_preview_device_rects(mgr, previews)?;
    let live_id = live_tile_brush.as_deref().map(LiveTileBrush::stroke_id);
    let u0 = scene::spatial::TILE_APRON as f32 / scene::spatial::TILE_PHYSICAL as f32;
    let u1 = (scene::spatial::TILE_APRON + scene::spatial::TILE_LOGICAL) as f32 / scene::spatial::TILE_PHYSICAL as f32;
    let mut owned_tiles: Vec<(WorldRect, [f32; 4], Arc<Vec<u8>>)> = Vec::with_capacity(visible.len());
    let mut static_visible = Vec::with_capacity(visible.len());
    let mut active_async = std::collections::BTreeSet::new();
    let mut async_jobs = Vec::new();
    let mut active_warm = std::collections::BTreeSet::new();
    let mut urgent_warm: Vec<photocraft_engine::world_tiles::SplitWarmJob> = Vec::new();
    let mut pending = 0usize;
    let mut anim_pending = 0usize;
    let mut pending_assets = 0usize;
    let mut missing = Vec::new();
    let mut has_any_local_brush = false;
    let mut live_blend_tiles = Vec::new();
    for &tile in &visible {
        let phys = tile.physical_rect();
        if live_blend.is_some_and(|lb| lb.total_dirty.intersects(&phys)) {
            has_any_local_brush = true;
            live_blend_tiles.push(tile);
            continue;
        }
        let has_local_brush = live_id.is_some_and(|lsid| dynamic_items.previews.iter().any(|(r, (sid, _))| *sid == lsid && r.intersects(&phys)));
        if has_local_brush && let Some(lsid) = live_id {
            has_any_local_brush = true;
            let live_r = match live_tile_brush.as_deref_mut() {
                Some(lb) => {
                    lb.ensure_lod(tile.lod);
                    lb.raster_for_tile(tile).map_err(|e| e.to_string())?.map(|(_, r)| (lsid, r))
                }
                None => None,
            };
            let has_anim = dynamic_items.anim_media.iter().any(|(r, _)| r.intersects(&phys));
            let bg_sig = if has_anim { crate::komaphone_world_gpu::compute_bg_anim_tile_sig(scope_gen, edit_seq, Some(lsid), phys, &dynamic_items) } else { 0 };
            let batch =
                mgr.render_live_tiles_nonblocking(&[(tile, bg_sig, has_anim, live_r)], lsid, elapsed_ms, previews, resolve_media).map_err(|e| e.to_string())?;
            if let Some((_, res)) = batch.into_iter().next() {
                let rgba8 = Arc::new(res.rgba8);
                if res.used_stale_anim_cache {
                    active_async.insert(tile);
                    async_jobs.push((tile, bg_sig, elapsed_ms));
                    anim_pending += 1;
                }
                if res.used_stale_base {
                    pending += 1;
                }
                if res.used_cold_split_fallback {
                    let devs = crate::komaphone_world_gpu::tile_split_devices_for(phys, &preview_rects, None);
                    if !devs.is_empty() {
                        active_warm.insert(tile);
                        let wsig = crate::komaphone_world_gpu::compute_warm_sig(scope_gen, edit_seq, tile, bg_sig, &devs);
                        urgent_warm.push((tile, wsig, elapsed_ms, devs));
                        anim_pending += 1;
                    }
                }
                if !res.used_stale_base && !res.used_cold_split_fallback && !res.used_stale_anim_cache && res.pending_assets.is_empty() {
                    mgr.record_live_handoff(tile, lsid, edit_seq, Arc::clone(&rgba8));
                }
                if !has_anim && !mgr.has_valid_cpu_tile(tile) {
                    static_visible.push(tile);
                }
                owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], rgba8));
            }
            continue;
        }
        let has_peer_or_anim =
            dynamic_items.previews.iter().any(|(r, _)| r.intersects(&phys)) || dynamic_items.anim_media.iter().any(|(r, _)| r.intersects(&phys));
        if has_peer_or_anim {
            active_async.insert(tile);
            let dyn_sig = crate::komaphone_world_gpu::compute_dynamic_tile_sig(scope_gen, edit_seq, None, 0, phys, &dynamic_items);
            if let Some(hit) = mgr.get_valid_dynamic_tile(tile, dyn_sig) {
                owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], hit.rgba8));
            } else {
                async_jobs.push((tile, dyn_sig, elapsed_ms));
                anim_pending += 1;
                if let Some(prev) = mgr.get_any_valid_dynamic_tile(tile) {
                    owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], prev.rgba8));
                } else if let Some(stat) = mgr.get_any_cpu_tile(tile) {
                    owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], stat.rgba8));
                    pending += 1;
                } else if let Some(fb) = mgr.synthesize_fallback_rgba8(tile) {
                    owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], fb));
                    pending += 1;
                    missing.push(tile);
                } else {
                    pending += 1;
                    missing.push(tile);
                }
            }
            continue;
        }
        static_visible.push(tile);
        if let Some(hit) = mgr.get_valid_cpu_tile(tile) {
            pending_assets = pending_assets.saturating_add(hit.pending_assets);
            owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], hit.rgba8));
        } else {
            pending += 1;
            if let Some(stale) = mgr.get_any_cpu_tile(tile) {
                owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], stale.rgba8));
            } else if let Some(fb) = mgr.synthesize_fallback_rgba8(tile) {
                owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], fb));
                missing.push(tile);
            } else {
                missing.push(tile);
            }
        }
    }
    if let Some(lb) = live_blend
        && !live_blend_tiles.is_empty()
    {
        let composed_batch =
            mgr.render_live_blend_tiles_nonblocking(&live_blend_tiles, elapsed_ms, previews, lb.preview, resolve_media).map_err(|e| e.to_string())?;
        for (tile, res) in composed_batch {
            pending_assets = pending_assets.saturating_add(res.pending_assets.len());
            if res.used_cold_split_fallback {
                let devs = crate::komaphone_world_gpu::tile_split_devices_for(tile.physical_rect(), &preview_rects, None);
                if !devs.is_empty() {
                    active_warm.insert(tile);
                    let wsig = crate::komaphone_world_gpu::compute_warm_sig(scope_gen, edit_seq, tile, 0, &devs);
                    urgent_warm.push((tile, wsig, elapsed_ms, devs));
                }
            }
            owned_tiles.push((tile.logical_rect(), [u0, u0, u1, u1], Arc::new(res.rgba8)));
        }
    }
    if let Some(lsid) = live_id {
        let peer_only: Vec<SharedStroke> = previews.iter().filter(|p| p.stroke.id != lsid).cloned().collect();
        let local_layer = previews.iter().find(|p| p.visible && p.stroke.id == lsid).map_or(0, |p| p.stroke.layer);
        mgr.schedule_dynamic_tiles(active_async, &async_jobs, &peer_only);
        mgr.schedule_split_warm_tiles_for_layer(active_warm, &urgent_warm, &[], local_layer);
    } else if let Some(lb) = live_blend
        && !live_blend_tiles.is_empty()
    {
        mgr.schedule_dynamic_tiles(active_async, &async_jobs, previews);
        mgr.schedule_split_warm_tiles_for_layer(active_warm, &urgent_warm, &[], lb.preview.layer);
    } else {
        mgr.schedule_dynamic_tiles(active_async, &async_jobs, previews);
        mgr.schedule_split_warm_tiles(std::collections::BTreeSet::new(), &[], &[]);
    }
    mgr.schedule_view_interactive(view, target_lod, &static_visible, &missing, !has_any_local_brush);
    let incomplete = pending > 0 || anim_pending > 0;
    let refs: Vec<(WorldRect, [f32; 4], &[u8])> = owned_tiles.iter().map(|(r, uv, b)| (*r, *uv, b.as_slice())).collect();
    let tex = presenter.present_tiles_for_review(ctx, view, density, scope_gen, incomplete, retain_stale_for_review, &refs)?;
    *stats = crate::komaphone_world_gpu::Stats {
        visible_tiles: visible.len(),
        pending_tiles: pending,
        anim_pending_tiles: anim_pending,
        pending_assets,
        target_lod,
        is_refining: pending > 0 || (retain_stale_for_review && incomplete),
        ..Default::default()
    };
    Ok(tex)
}
