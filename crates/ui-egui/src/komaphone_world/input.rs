use super::{
    Camera, Draft, Pan, PhotocraftApp, Rect, Viewport, WorldBrushResize, WorldShapeKind, WorldShapeMode, WorldTool, active_layer_edit_error, active_world_tool,
    json,
    line::{LineDraft, build_line_patch},
    refresh_locked_line_width, refresh_locked_shape_width, refresh_locked_width_from_brush, run, scene,
    shape::{ShapeDraft, build_shape_patch},
    sync_world_tool,
};
use scene::coordinates;
use std::sync::atomic::{AtomicU64, Ordering};

static WORLD_BRUSH_RESIZE_KEY: AtomicU64 = AtomicU64::new(0);
pub(super) const ALPHA_LOCK_ERASER_TOAST: &str = "Alpha lock is on — unlock transparent pixels to erase";
#[cfg(test)]
mod tests;

fn stroke_seed(id: scene::StrokeId) -> u64 {
    id.as_str().get(..16).and_then(|hex| u64::from_str_radix(hex, 16).ok()).filter(|&n| n != 0).unwrap_or(1)
}

fn pen_sample(pen: crate::stylus::PenSample, time_ms: f64) -> scene::brush::StrokeSample {
    scene::brush::StrokeSample {
        pressure: pen.pressure,
        tilt_x: pen.tilt_x,
        tilt_y: pen.tilt_y,
        rotation: pen.rotation,
        wheel: 1.0,
        time_ms: if time_ms.is_finite() && time_ms >= 0.0 { time_ms } else { 0.0 },
    }
}

fn brush_wants_time(b: &scene::brush::StrokeBrush) -> bool {
    b.build_up || !b.spacing_enabled || b.smoothing.as_ref().is_some_and(|sm| sm.catch_up && !sm.pulled_string)
}

fn samples_needed(brush: Option<&scene::brush::StrokeBrush>, samples: &[scene::brush::StrokeSample]) -> bool {
    brush.is_some_and(|b| b.build_up || !b.spacing_enabled || b.smoothing.is_some())
        || samples.iter().any(|s| {
            (s.pressure - 1.0).abs() > 1e-4 || s.tilt_x.abs() > 1e-4 || s.tilt_y.abs() > 1e-4 || s.rotation.abs() > 1e-4 || (s.wheel - 1.0).abs() > 1e-4
        })
}

pub(crate) fn oversized_stroke_message(lock_width: bool) -> &'static str {
    if lock_width {
        "This thickness exceeds the canvas stroke limit at this scale. Unlock thickness, reduce the brush size, or zoom out."
    } else {
        "This thickness exceeds the canvas stroke limit at this scale. Reduce the brush size or zoom in."
    }
}

fn begin_world_draft(
    app: &mut PhotocraftApp,
    account: photocraft_engine::worlds::Account,
    current: &Viewport,
    screen: [f64; 2],
    now: f64,
    pen: crate::stylus::PenSample,
    shift_chain: bool,
) -> Result<Draft, String> {
    let layer = active_layer_edit_error(app).map_err(str::to_owned)?;
    let lock_alpha = super::layer_meta(app, layer).is_some_and(|l| l.lock_alpha);
    sync_world_tool(app);
    let tool = active_world_tool(app);
    let mut brush = app.session.tools.brush.clone();
    let _ = app.session.load_brush_tips(&mut brush);
    brush.color = app.session.tools.foreground;
    brush.background = app.session.tools.background;
    match tool {
        crate::Tool::Pencil => {
            brush.aliased = true;
            brush.hardness = 1.0;
            brush.flow = 1.0;
            brush.erase = crate::paint_mouse::clears(app, tool);
            if brush.erase {
                brush.behind = false;
                brush.mode = photocraft_color::BlendMode::Normal;
            }
        }
        crate::Tool::Eraser => {
            brush.erase = true;
            brush.behind = false;
            brush.mode = photocraft_color::BlendMode::Normal;
        }
        _ => {
            brush.erase = crate::paint_mouse::clears(app, tool);
            if brush.erase {
                brush.behind = false;
                brush.mode = photocraft_color::BlendMode::Normal;
            }
        }
    }
    if lock_alpha && brush.erase {
        app.ui.world.cursor_toast = Some((ALPHA_LOCK_ERASER_TOAST.into(), egui::pos2(screen[0] as f32, screen[1] as f32), web_time::Instant::now()));
        return Err(ALPHA_LOCK_ERASER_TOAST.into());
    }
    let id = photocraft_engine::worlds::new_stroke_id().map_err(|e| e.to_string())?;
    brush.seed = stroke_seed(id);
    let width = if app.ui.world.tools.lock_width {
        app.ui.world.world_locked_width.map_or(f64::from(brush.size) / current.camera.zoom, |(depth, local)| {
            local * 100.0_f64.powi(i32::from(current.camera.region.depth) - i32::from(depth))
        })
    } else {
        f64::from(brush.size) / current.camera.zoom
    };
    if !width.is_finite() || width <= 0.0 || width > 2048.0 {
        return Err(oversized_stroke_message(app.ui.world.tools.lock_width).into());
    }
    let start = coordinates::screen_to_point(current, screen).map_err(|error| error.to_string())?;
    let anchor = coordinates::target(current.camera.canvas, start, current.camera.region.depth, current.camera.zoom).map_err(|error| error.to_string())?.region;
    let mut draft_stroke = crate::komaphone_stroke_draft::DraftStroke {
        viewport: current.clone(),
        anchor,
        points: Vec::new(),
        width,
        color: scene::Srgba { rgba: [brush.color[0], brush.color[1], brush.color[2], brush.opacity.clamp(0.0, 1.0)] },
        erase: brush.erase,
        warning: None,
    };
    let mut samples = Vec::new();
    // `Shift`-click straight-line chaining (`SK-D07`): seed the stroke with the previous stroke's
    // endpoint on the same canvas and layer when it lies within `MAX_STROKE_LOCAL` of the anchor.
    if shift_chain
        && matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser)
        && let Some((prev_canvas, prev_layer, prev_world, prev_pressure)) = app.ui.world.last_stroke_end
        && prev_canvas == current.camera.canvas
        && prev_layer == layer
        && let Ok(prev_local) = coordinates::local_at(&anchor, prev_world)
        && prev_local.iter().all(|v| v.is_finite() && v.abs() <= scene::MAX_STROKE_LOCAL)
    {
        draft_stroke.points.push(prev_local);
        let prev_pen = crate::stylus::PenSample { pressure: prev_pressure, ..pen };
        samples.push(pen_sample(prev_pen, 0.0));
    }
    let before_len = draft_stroke.points.len();
    crate::komaphone_stroke_draft::append_draft(&mut draft_stroke, screen)?;
    if draft_stroke.points.len() > before_len {
        let t_ms = if samples.is_empty() { 0.0 } else { 1.0 };
        samples.push(pen_sample(pen, t_ms));
    }
    let smoothing_zoom = if current.camera.zoom.is_finite() && current.camera.zoom > 0.0 { current.camera.zoom as f32 } else { 1.0 };
    let stroke_brush = Box::new(photocraft_engine::world_brush::to_stroke_brush(&brush, smoothing_zoom, false).map_err(|e| e.to_string())?);
    let preview_brush = Box::new(photocraft_engine::world_brush::to_stroke_brush(&brush, smoothing_zoom, true).map_err(|e| e.to_string())?);
    Ok(Draft {
        account,
        id,
        layer,
        preserve_alpha: lock_alpha,
        stroke: draft_stroke,
        brush: Some(stroke_brush),
        preview_brush: Some(preview_brush),
        samples,
        start_time: now,
        last_screen: screen,
        last_tick_time: now,
        drawing: true,
        submitted: false,
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn blender_stroke_point(screen: [f64; 2], pen: crate::stylus::PenSample, elapsed_ms: f64) -> photocraft_paint::StrokePoint {
    let mut pt = photocraft_paint::StrokePoint::new(screen[0], screen[1], pen.pressure);
    pt.tilt_x = pen.tilt_x;
    pt.tilt_y = pen.tilt_y;
    pt.rotation = pen.rotation;
    pt.time = if elapsed_ms.is_finite() && elapsed_ms >= 0.0 { elapsed_ms } else { 0.0 };
    pt
}

fn begin_world_blender(
    app: &mut PhotocraftApp,
    account: photocraft_engine::worlds::Account,
    current: &Viewport,
    screen: [f64; 2],
    now: f64,
    pen: crate::stylus::PenSample,
    pixels_per_point: f32,
) -> Result<(), String> {
    let layer = active_layer_edit_error(app).map_err(str::to_owned)?;
    sync_world_tool(app);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut brush = app.session.tools.brush.clone();
        let _ = app.session.load_brush_tips(&mut brush);
        brush.color = app.session.tools.foreground;
        brush.background = app.session.tools.background;
        brush.erase = false;
        let smudge = brush.smudge.unwrap_or_default();
        if app.ui.world.tools.lock_width
            && let Some((depth, local)) = app.ui.world.world_locked_width
        {
            let width_world = local * 100.0_f64.powi(i32::from(current.camera.region.depth) - i32::from(depth));
            let screen_px = width_world * current.camera.zoom;
            if screen_px.is_finite() && screen_px > 0.0 {
                brush.size = (screen_px as f32).clamp(1.0, photocraft_paint::MAX_BRUSH_SIZE);
            }
        }
        let active = app.session.worlds.active.as_ref().ok_or_else(|| "Open a shared canvas first".to_owned())?;
        let canvas = active.info.canvas;
        let hidden_layers = active.viewer.hidden_layers;
        let display = std::sync::Arc::clone(&active.display);
        let index = if let Some(idx) = app.world_render.current_index_for(&display) {
            idx
        } else if let Some(idx) = app.session.worlds.prepared_index_for(&display) {
            idx
        } else {
            let renderer = photocraft_engine::world_media::WorldRenderer::new(&display).map_err(|e| e.to_string())?;
            let idx = std::sync::Arc::clone(renderer.index());
            app.session.worlds.set_prepared_index(std::sync::Arc::clone(&idx));
            idx
        };
        let spec = photocraft_engine::world_blender::BlenderCaptureSpec::from_viewport(current, pixels_per_point).map_err(|e| e.to_string())?;
        let mut cached_blobs: std::collections::BTreeMap<scene::shared::media::AssetHash, std::sync::Arc<Vec<u8>>> = std::collections::BTreeMap::new();
        if let Ok(rect) = scene::spatial::viewport_world_rect(&spec.capture_view) {
            let world = index.world();
            for mid in index.query_world_rect_media(rect) {
                if let Some(shared) = world.media.get(&mid) {
                    for mf in &shared.media.frames {
                        if !cached_blobs.contains_key(&mf.hash)
                            && let Ok(Some(bytes)) = app.session.worlds.assets.bytes(mf)
                        {
                            cached_blobs.insert(mf.hash, bytes);
                        }
                    }
                }
            }
            for pid in index.query_world_rect_patches(rect) {
                if let Some(shared) = world.patches.get(&pid) {
                    for (hash, _, _) in shared.patch.typed_assets() {
                        if !cached_blobs.contains_key(&hash)
                            && let Some(bytes) = app.session.world_cached_patch_blob(canvas, hash)
                        {
                            cached_blobs.insert(hash, bytes);
                        }
                    }
                }
            }
        }
        let resolve_asset: photocraft_engine::world_blender::BlenderAssetResolver = std::sync::Arc::new(move |frame| {
            cached_blobs
                .get(&frame.hash)
                .map(|b| (**b).clone())
                .ok_or_else(|| photocraft_engine::EngineError::Other("Wait for visible canvas media and patches to finish loading before blending".into()))
        });
        let elapsed_ms = ((now.max(0.0)) * 1000.0) as u64;
        let worker = photocraft_engine::world_blender::AsyncWorldBlender::start(photocraft_engine::world_blender::AsyncBlenderRequest {
            index,
            view: current.clone(),
            pixels_per_point,
            layer,
            hidden_layers,
            elapsed_ms,
            brush,
            smudge,
            fg_color: app.session.tools.foreground,
            resolve_asset,
        })
        .map_err(|e| e.to_string())?;
        let mut active_blender = super::render::ActiveBlender::new(account, current.camera.canvas, worker, now);
        active_blender.push_screen_point(blender_stroke_point(screen, pen, 0.0));
        app.world_render.live_blender = Some(Box::new(active_blender));
        app.ui.world.blender_active = true;
        app.ui.world.message = None;
        Ok(())
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (account, current, screen, now, pen, layer, pixels_per_point);
        Err("Shared canvas blender requires the native app".into())
    }
}

fn move_blender(app: &mut PhotocraftApp, screen: [f64; 2], now: f64, pen: crate::stylus::PenSample) -> bool {
    if !app.ui.world.blender_active {
        return false;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let same_scope = app.world_render.live_blender.as_deref().is_some_and(|b| {
            !b.finish_requested
                && app.session.worlds.active_account() == Some(&b.account)
                && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == b.canvas)
        });
        if !same_scope {
            app.world_render.clear_live_blender();
            app.ui.world.blender_active = false;
            return false;
        }
        if let Some(blender) = app.world_render.live_blender.as_deref_mut() {
            let elapsed_ms = ((now - blender.start_time).max(0.0)) * 1000.0;
            return blender.push_screen_point(blender_stroke_point(screen, pen, elapsed_ms));
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (screen, now, pen);
    }
    false
}

#[cfg(not(target_arch = "wasm32"))]
fn commit_finished_blend(app: &mut PhotocraftApp, result: photocraft_engine::Result<Option<photocraft_engine::world_blender::FinishedBlendPatch>>) {
    match result {
        Ok(Some(finished)) => {
            // Frame-0 instant optimistic display: register pre-decoded frames into tile_manager
            // and commit directly via `world_commit_trusted_patch`, bypassing UI PNG/base64 round-trips.
            app.world_render.register_decoded_patch_frames(finished.rgba_hash, finished.rgba_frame, Some(finished.mask_hash), Some(finished.mask_frame));
            match app.session.world_commit_trusted_patch(finished.patch.canvas, finished.patch, finished.blobs) {
                Ok(_) => {
                    app.ui.world.message = None;
                }
                Err(error) => {
                    app.ui.world.message = Some(error.to_string());
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            app.ui.world.message = Some(error.to_string());
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn poll_pending_blender(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let same_scope = app.world_render.live_blender.as_deref().is_some_and(|b| {
        app.session.worlds.active_account() == Some(&b.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == b.canvas)
    });
    if app.world_render.live_blender.is_some() && !same_scope {
        app.world_render.clear_live_blender();
        app.ui.world.blender_active = false;
        return;
    }
    let finished_opt = if let Some(blender) = app.world_render.live_blender.as_deref_mut()
        && blender.finish_requested
    {
        if let Some(res) = blender.worker.poll_finish() {
            Some(res)
        } else {
            ctx.request_repaint();
            None
        }
    } else {
        None
    };
    if let Some(res) = finished_opt {
        app.world_render.live_blender = None;
        commit_finished_blend(app, res);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn flush_finishing_blender_blocking(app: &mut PhotocraftApp) {
    let finishing = app.world_render.live_blender.as_deref().is_some_and(|b| b.finish_requested);
    if !finishing {
        return;
    }
    let Some(blender) = app.world_render.live_blender.take() else {
        return;
    };
    let same_scope =
        app.session.worlds.active_account() == Some(&blender.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == blender.canvas);
    if !same_scope {
        blender.worker.cancel();
        return;
    }
    if let Some(res) = blender.worker.poll_finish() {
        commit_finished_blend(app, res);
        return;
    }
    let Ok(patch_id) = photocraft_engine::worlds::new_patch_id() else {
        blender.worker.cancel();
        return;
    };
    let res = blender.worker.finish(patch_id, blender.canvas, blender.account.profile);
    commit_finished_blend(app, res);
}

pub(super) fn finish_blender(app: &mut PhotocraftApp) {
    if !app.ui.world.blender_active {
        return;
    }
    app.ui.world.blender_active = false;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let same_scope = app.world_render.live_blender.as_deref().is_some_and(|b| {
            app.session.worlds.active_account() == Some(&b.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == b.canvas)
        });
        if !same_scope {
            app.world_render.clear_live_blender();
            return;
        }
        let patch_id = match photocraft_engine::worlds::new_patch_id() {
            Ok(id) => id,
            Err(error) => {
                app.world_render.clear_live_blender();
                app.ui.world.message = Some(error.to_string());
                return;
            }
        };
        let requested = if let Some(blender) = app.world_render.live_blender.as_deref_mut() {
            if blender.finish_requested {
                return;
            }
            blender.finish_requested = true;
            blender.worker.request_finish(patch_id, blender.canvas, blender.account.profile)
        } else {
            return;
        };
        if let Err(error) = requested {
            app.world_render.clear_live_blender();
            app.ui.world.message = Some(error.to_string());
        } else if let Some(res) = app.world_render.live_blender.as_deref_mut().and_then(|b| b.worker.poll_finish()) {
            app.world_render.live_blender = None;
            commit_finished_blend(app, res);
        }
    }
}

fn apply_paint_bucket(app: &mut PhotocraftApp, current: &Viewport, screen: [f64; 2], cursor_pos: egui::Pos2) {
    let layer = match active_layer_edit_error(app) {
        Ok(l) => l,
        Err(msg) => {
            app.ui.world.message = Some(msg.to_owned());
            return;
        }
    };
    let max_side = f64::from(scene::shared::patch::MAX_PATCH_SIDE);
    let max_dim = f64::from(current.width.max(current.height).max(1));
    let scale = (max_side / max_dim).min(1.0);
    let w = ((f64::from(current.width) * scale).round() as u32).clamp(1, scene::shared::patch::MAX_PATCH_SIDE);
    let h = ((f64::from(current.height) * scale).round() as u32).clamp(1, scene::shared::patch::MAX_PATCH_SIDE);
    let sx = (screen[0] * scale).floor().clamp(0.0, f64::from(w.saturating_sub(1))) as u32;
    let sy = (screen[1] * scale).floor().clamp(0.0, f64::from(h.saturating_sub(1))) as u32;
    let [r, g, b, a] = app.session.tools.foreground;
    let color = scene::Srgba { rgba: [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), a.clamp(0.0, 1.0)] };
    let payload = json!({
        "x": sx,
        "y": sy,
        "width": w,
        "height": h,
        "scale": scale,
        "color": color,
        "tolerance": app.ui.world.fill_tolerance,
        "expand": app.ui.world.fill_expand.min(2),
        "antiAlias": app.ui.world.fill_anti_alias,
        "sampleAllLayers": app.ui.world.fill_all_layers,
        "layer": layer,
    });
    match app.run("komaphone.world.paintBucket", payload) {
        Ok(val) => {
            app.ui.world.message = None;
            app.ui.world.cursor_toast = None;
            crate::komaphone_quick_wheel::record_recent_color(&mut app.ui.komaphone.quick_wheel, [color.rgba[0], color.rgba[1], color.rgba[2]]);
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(patch_str) = val.get("patch").and_then(serde_json::Value::as_str)
                && let Ok(patch_id) = scene::shared::PatchId::new(patch_str)
                && let Some(active) = app.session.worlds.active.as_ref()
                && let Some(shared) = active.display.patches.get(&patch_id)
            {
                let canvas = active.info.canvas;
                let patch = shared.patch.clone();
                for (hash, _, role) in patch.typed_assets() {
                    if let Some(bytes) = app.session.world_cached_patch_blob(canvas, hash) {
                        app.world_render.register_patch_asset_png(hash, patch.pixel_w, patch.pixel_h, role, &bytes);
                        if role == scene::shared::PatchAssetRole::Gray8 {
                            app.world_render.apply_committed_fill_patch_handoff(canvas, &patch, &bytes);
                        }
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            let _ = val;
        }
        Err(error) => {
            if error.contains("Area isn't closed on screen") || error.contains("Transparent pixels are locked") {
                app.ui.world.cursor_toast = Some((error.clone(), cursor_pos, web_time::Instant::now()));
            }
            app.ui.world.message = Some(error);
        }
    }
}

fn sample_eyedropper(app: &mut PhotocraftApp, current: &Viewport, screen: [f64; 2], elapsed_ms: u64) {
    #[cfg(not(target_arch = "wasm32"))]
    match super::render::sample_visible_pixel(app, current, screen, elapsed_ms) {
        Ok(rgba) => {
            app.ui.world.message = None;
            if app.run("tools.setColors", json!({ "foreground": rgba })).is_ok() {
                app.ui.world.tools.color = app.session.tools.foreground;
                crate::komaphone_quick_wheel::record_recent_color(&mut app.ui.komaphone.quick_wheel, [rgba[0], rgba[1], rgba[2]]);
            }
        }
        Err(error) => {
            app.ui.world.message = Some(error);
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, current, screen, elapsed_ms);
    }
}

fn begin_line_draft(
    app: &mut PhotocraftApp,
    account: photocraft_engine::worlds::Account,
    current: &Viewport,
    screen: [f64; 2],
    modifiers: egui::Modifiers,
) -> Result<LineDraft, String> {
    let layer = active_layer_edit_error(app).map_err(str::to_owned)?;
    let preserve_alpha = super::layer_meta(app, layer).is_some_and(|l| l.lock_alpha);
    sync_world_tool(app);
    let mut options = app.ui.world.line;
    options.sanitize();
    let zoom = current.camera.zoom;
    if !zoom.is_finite() || zoom <= 0.0 {
        return Err("Canvas zoom is invalid".into());
    }
    let width_local = if app.ui.world.tools.lock_width {
        app.ui
            .world
            .line_locked_width
            .map_or(f64::from(options.weight) / zoom, |(depth, local)| local * 100.0_f64.powi(i32::from(current.camera.region.depth) - i32::from(depth)))
    } else {
        f64::from(options.weight) / zoom
    };
    if !width_local.is_finite() || width_local <= 0.0 || width_local > 2048.0 {
        return Err(oversized_stroke_message(app.ui.world.tools.lock_width).into());
    }
    let screen_width = (width_local * zoom).clamp(0.5, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
    let arrow_scale = if app.ui.world.tools.lock_width { (screen_width / f64::from(options.weight).max(1e-3)).clamp(0.05, 64.0) } else { 1.0 };
    let start = coordinates::screen_to_point(current, screen).map_err(|error| error.to_string())?;
    let anchor = coordinates::target(current.camera.canvas, start, current.camera.region.depth, zoom).map_err(|error| error.to_string())?.region;
    let id = photocraft_engine::worlds::new_stroke_id().map_err(|error| error.to_string())?;
    let fg = app.session.tools.foreground;
    let color = scene::Srgba { rgba: [fg[0].clamp(0.0, 1.0), fg[1].clamp(0.0, 1.0), fg[2].clamp(0.0, 1.0), options.opacity.clamp(0.0, 1.0)] };
    Ok(LineDraft {
        account,
        canvas: current.camera.canvas,
        id,
        layer,
        preserve_alpha,
        viewport: current.clone(),
        anchor,
        start_screen: screen,
        end_screen: screen,
        last_pointer_screen: screen,
        modifiers,
        reposition: false,
        width_local,
        screen_width,
        arrow_scale,
        color,
        options,
    })
}

/// Build the optional `StrokeBrush` for a plain solid round-capped line (`brush: None` when
/// opaque to use the exact 106-bit capsule rasterizer; `StrokeBrush` when `opacity < 1.0`
/// because legacy `brush: None` strokes require `alpha == 1.0` on client and server).
fn line_stroke_brush(draft: &LineDraft, preview: bool) -> Result<Option<Box<scene::brush::StrokeBrush>>, String> {
    let opacity = draft.color.rgba[3].clamp(0.0, 1.0);
    if (opacity - 1.0).abs() <= f32::EPSILON {
        return Ok(None);
    }
    let mut brush = photocraft_paint::BrushSettings {
        size: (draft.screen_width as f32).clamp(0.5, photocraft_paint::MAX_BRUSH_SIZE),
        hardness: 1.0,
        spacing: 0.05,
        spacing_enabled: true,
        opacity,
        flow: 1.0,
        pressure_size: false,
        pressure_opacity: false,
        color: [draft.color.rgba[0], draft.color.rgba[1], draft.color.rgba[2], 1.0],
        erase: false,
        behind: false,
        mode: photocraft_color::BlendMode::Normal,
        tip: photocraft_paint::TipShape::Round,
        smoothing: photocraft_paint::Smoothing { enabled: false, amount: 0.0, ..Default::default() },
        seed: stroke_seed(draft.id),
        ..Default::default()
    };
    brush.shape_dynamics.enabled = false;
    brush.scattering.enabled = false;
    brush.texture.enabled = false;
    brush.dual_brush.enabled = false;
    brush.color_dynamics.enabled = false;
    brush.transfer.enabled = false;
    let zoom = draft.viewport.camera.zoom;
    let smoothing_zoom = if zoom.is_finite() && zoom > 0.0 { zoom as f32 } else { 1.0 };
    let converted = photocraft_engine::world_brush::to_stroke_brush(&brush, smoothing_zoom, preview).map_err(|e| e.to_string())?;
    Ok(Some(Box::new(converted)))
}

/// Suppress strictly client-side no-op `(preserve_alpha || erase)` commits BEFORE op submission
/// (`EW24-07`) ONLY when the prepared index matches `active.display` (`canvas`, `revision`,
/// `layers_revision`), no remote peer preview or `retained_visual_drafts` entry targets `(canvas, layer)`,
/// and either `layer_object_count(layer) == 0` or no visible object on `layer` intersects `edit_rect`.
fn should_suppress_noop_alpha_or_erase_commit(
    app: &PhotocraftApp,
    canvas: scene::CanvasId,
    layer: u8,
    preserve_alpha: bool,
    erase: bool,
    edit_rect: impl FnOnce() -> Option<scene::spatial::WorldRect>,
) -> bool {
    if !preserve_alpha && !erase {
        return false;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, canvas, layer, edit_rect);
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(active) = app.session.worlds.active.as_ref().filter(|a| a.info.canvas == canvas) else {
            return false;
        };
        let Some(index) = app.world_render.current_index_for(&active.display) else {
            return false;
        };
        let own_device = app.session.worlds.active_account().map(|a| a.device);
        let has_peer_preview_on_layer = app.session.worlds.peers.iter().any(|peer| {
            peer.camera.canvas == canvas
                && own_device.is_none_or(|d| d != peer.device)
                && !peer.preview.is_empty()
                && peer.stroke.as_ref().is_some_and(|s| s.layer == layer)
        }) || app.session.worlds.retained_peer_previews.iter().any(|((c, dev, _), retained)| {
            *c == canvas && own_device.is_none_or(|d| d != *dev) && retained.stroke.visible && retained.stroke.stroke.layer == layer
        });
        if has_peer_preview_on_layer {
            return false;
        }
        if app.ui.world.retained_visual_drafts.iter().any(|entry| entry.draft.stroke.viewport.camera.canvas == canvas && entry.draft.layer == layer) {
            return false;
        }
        if index.layer_object_count(layer) == 0 {
            return true;
        }
        let Some(rect) = edit_rect() else {
            return false;
        };
        !index.layer_rect_has_any_object(layer, rect)
    }
}

fn finish_line_draft(app: &mut PhotocraftApp, draft: LineDraft, pixels_per_point: f32) {
    let same_scope =
        app.session.worlds.active_account() == Some(&draft.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == draft.canvas);
    if !same_scope || super::reviewing(app) || !draft.is_long_enough() {
        return;
    }
    match active_layer_edit_error(app) {
        Ok(layer) if layer == draft.layer => {}
        Ok(_) => {
            app.ui.world.message = Some("Active layer changed while drawing line.".into());
            return;
        }
        Err(msg) => {
            app.ui.world.message = Some(msg.to_owned());
            return;
        }
    }
    if draft.options.uses_stroke() {
        let to_local = |pt: [f64; 2]| -> Result<[f64; 2], String> {
            let local = coordinates::screen_to_point(&draft.viewport, pt)
                .and_then(|world_pt| coordinates::local_at(&draft.anchor, world_pt))
                .map_err(|error| error.to_string())?;
            if local.iter().any(|v| !v.is_finite() || v.abs() > scene::MAX_STROKE_LOCAL) {
                return Err("This line reached its local extent. Zoom out or draw a shorter line.".into());
            }
            Ok(local)
        };
        let end = draft.effective_end_screen();
        let (p0, p1) = match (to_local(draft.start_screen), to_local(end)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(err), _) | (_, Err(err)) => {
                app.ui.world.message = Some(err);
                return;
            }
        };
        let stroke_brush = match line_stroke_brush(&draft, false) {
            Ok(b) => b,
            Err(err) => {
                app.ui.world.message = Some(err);
                return;
            }
        };
        let preview_brush = if stroke_brush.is_some() { line_stroke_brush(&draft, true).ok().flatten() } else { None };
        let color =
            if stroke_brush.is_some() { draft.color } else { scene::Srgba { rgba: [draft.color.rgba[0], draft.color.rgba[1], draft.color.rgba[2], 1.0] } };
        let rgb = [color.rgba[0], color.rgba[1], color.rgba[2]];
        let stroke = crate::komaphone_stroke_draft::DraftStroke {
            viewport: draft.viewport,
            anchor: draft.anchor,
            points: vec![p0, p1],
            width: draft.width_local,
            color,
            erase: false,
            warning: None,
        };
        let preserve_alpha = draft.preserve_alpha || super::layer_meta(app, draft.layer).is_some_and(|l| l.lock_alpha);
        app.ui.world.draft = Some(Box::new(Draft {
            account: draft.account,
            id: draft.id,
            layer: draft.layer,
            preserve_alpha,
            stroke,
            brush: stroke_brush,
            preview_brush,
            samples: Vec::new(),
            start_time: 0.0,
            last_screen: end,
            last_tick_time: 0.0,
            drawing: false,
            submitted: false,
        }));
        finish(app);
        if app.ui.world.draft.as_ref().is_some_and(|d| d.submitted) {
            crate::komaphone_quick_wheel::record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
        }
        return;
    }

    let patch_id = match photocraft_engine::worlds::new_patch_id() {
        Ok(id) => id,
        Err(error) => {
            app.ui.world.message = Some(error.to_string());
            return;
        }
    };
    let mut draft = draft;
    if super::layer_meta(app, draft.layer).is_some_and(|l| l.lock_alpha) {
        draft.preserve_alpha = true;
    }
    let (patch, blobs) = match build_line_patch(&draft, patch_id, pixels_per_point) {
        Ok(built) => built,
        Err(error) => {
            app.ui.world.message = Some(error);
            return;
        }
    };
    if should_suppress_noop_alpha_or_erase_commit(app, draft.canvas, draft.layer, patch.preserve_alpha, false, || scene::spatial::patch_world_rect(&patch).ok())
    {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    for (hash, bytes) in &blobs {
        app.world_render.register_patch_asset_png(*hash, patch.pixel_w, patch.pixel_h, scene::shared::PatchAssetRole::Gray8, bytes);
        app.world_render.apply_committed_fill_patch_handoff(draft.canvas, &patch, bytes);
    }
    match app.session.world_commit_trusted_patch(draft.canvas, patch, blobs) {
        Ok(()) => {
            app.ui.world.message = None;
            let end = draft.effective_end_screen();
            if let Ok(world_pt) = coordinates::screen_to_point(&draft.viewport, end) {
                app.ui.world.last_stroke_end = Some((draft.canvas, draft.layer, world_pt, 1.0));
            }
            crate::komaphone_quick_wheel::record_recent_color(
                &mut app.ui.komaphone.quick_wheel,
                [draft.color.rgba[0], draft.color.rgba[1], draft.color.rgba[2]],
            );
        }
        Err(error) => {
            app.ui.world.message = Some(error.to_string());
        }
    }
}

fn begin_shape_draft(
    app: &mut PhotocraftApp,
    account: photocraft_engine::worlds::Account,
    current: &Viewport,
    kind: WorldShapeKind,
    screen: [f64; 2],
    modifiers: egui::Modifiers,
) -> Result<ShapeDraft, String> {
    let layer = active_layer_edit_error(app).map_err(str::to_owned)?;
    let preserve_alpha = super::layer_meta(app, layer).is_some_and(|l| l.lock_alpha);
    sync_world_tool(app);
    let mut options = app.ui.world.shape;
    options.sanitize();
    let zoom = current.camera.zoom;
    if !zoom.is_finite() || zoom <= 0.0 {
        return Err("Canvas zoom is invalid".into());
    }
    let width_local = if app.ui.world.tools.lock_width {
        app.ui
            .world
            .shape_locked_width
            .map_or(f64::from(options.stroke_width) / zoom, |(depth, local)| local * 100.0_f64.powi(i32::from(current.camera.region.depth) - i32::from(depth)))
    } else {
        f64::from(options.stroke_width) / zoom
    };
    if options.mode == WorldShapeMode::Outline && (!width_local.is_finite() || width_local <= 0.0 || width_local > 2048.0) {
        return Err(oversized_stroke_message(app.ui.world.tools.lock_width).into());
    }
    let screen_width = if width_local.is_finite() && width_local > 0.0 {
        (width_local * zoom).clamp(0.5, f64::from(photocraft_paint::MAX_BRUSH_SIZE))
    } else {
        f64::from(options.stroke_width).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE))
    };
    let radius_scale = if app.ui.world.tools.lock_width { (screen_width / f64::from(options.stroke_width).max(1e-3)).clamp(0.05, 64.0) } else { 1.0 };
    let fg = app.session.tools.foreground;
    let color = scene::Srgba { rgba: [fg[0].clamp(0.0, 1.0), fg[1].clamp(0.0, 1.0), fg[2].clamp(0.0, 1.0), options.opacity.clamp(0.0, 1.0)] };
    Ok(ShapeDraft {
        account,
        canvas: current.camera.canvas,
        layer,
        preserve_alpha,
        kind,
        viewport: current.clone(),
        start_screen: screen,
        end_screen: screen,
        last_pointer_screen: screen,
        modifiers,
        reposition: false,
        screen_width,
        radius_scale,
        color,
        options,
    })
}

pub(super) fn finish_shape_draft(app: &mut PhotocraftApp, draft: ShapeDraft, pixels_per_point: f32) {
    let same_scope =
        app.session.worlds.active_account() == Some(&draft.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == draft.canvas);
    if !same_scope || super::reviewing(app) || draft.effective_rect_screen().is_none() {
        return;
    }
    match active_layer_edit_error(app) {
        Ok(layer) if layer == draft.layer => {}
        Ok(_) => {
            app.ui.world.message = Some("Active layer changed while drawing shape.".into());
            return;
        }
        Err(msg) => {
            app.ui.world.message = Some(msg.to_owned());
            return;
        }
    }
    let patch_id = match photocraft_engine::worlds::new_patch_id() {
        Ok(id) => id,
        Err(error) => {
            app.ui.world.message = Some(error.to_string());
            return;
        }
    };
    let mut draft = draft;
    if super::layer_meta(app, draft.layer).is_some_and(|l| l.lock_alpha) {
        draft.preserve_alpha = true;
    }
    let (patch, blobs) = match build_shape_patch(&draft, patch_id, pixels_per_point) {
        Ok(built) => built,
        Err(error) => {
            app.ui.world.message = Some(error);
            return;
        }
    };
    if should_suppress_noop_alpha_or_erase_commit(app, draft.canvas, draft.layer, patch.preserve_alpha, false, || scene::spatial::patch_world_rect(&patch).ok())
    {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    for (hash, bytes) in &blobs {
        app.world_render.register_patch_asset_png(*hash, patch.pixel_w, patch.pixel_h, scene::shared::PatchAssetRole::Gray8, bytes);
        app.world_render.apply_committed_fill_patch_handoff(draft.canvas, &patch, bytes);
    }
    match app.session.world_commit_trusted_patch(draft.canvas, patch, blobs) {
        Ok(()) => {
            app.ui.world.message = None;
            crate::komaphone_quick_wheel::record_recent_color(
                &mut app.ui.komaphone.quick_wheel,
                [draft.color.rgba[0], draft.color.rgba[1], draft.color.rgba[2]],
            );
        }
        Err(error) => {
            app.ui.world.message = Some(error.to_string());
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_canvas_press(
    app: &mut PhotocraftApp,
    ui: &egui::Ui,
    rect: Rect,
    view: &Viewport,
    camera: &Camera,
    pos: egui::Pos2,
    button: egui::PointerButton,
    modifiers: egui::Modifiers,
    space: bool,
    reviewing: bool,
    now: f64,
    pen: crate::stylus::PenSample,
) -> bool {
    let screen = [f64::from(pos.x - rect.left()), f64::from(pos.y - rect.top())];
    if button == egui::PointerButton::Primary
        && !reviewing
        && !space
        && let Some(hit) = super::offscreen_peer_indicators(app, ui.ctx(), rect, view).into_iter().find(|ind| ind.pill_rect.contains(pos))
    {
        super::fly_to_peer_camera(app, &hit.camera);
        return false;
    }
    let mut moved_draft = false;
    let quick_pick = button == egui::PointerButton::Primary
        && modifiers.alt
        && matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Blender | WorldTool::Fill | WorldTool::Line);
    #[cfg(not(target_arch = "wasm32"))]
    flush_finishing_blender_blocking(app);
    let current = Viewport { camera: camera.clone(), ..view.clone() };
    if app.ui.world.tools.pan || space || button == egui::PointerButton::Middle {
        app.ui.world.pan = Some(Pan { camera: camera.clone(), start: screen, button });
    } else if !reviewing && (app.ui.world.tool == WorldTool::Eyedropper || quick_pick) {
        sample_eyedropper(app, &current, screen, (now.max(0.0) * 1000.0) as u64);
    } else if !reviewing && app.ui.world.tool == WorldTool::Fill {
        apply_paint_bucket(app, &current, screen, pos);
    } else if !reviewing && app.ui.world.tool == WorldTool::Line {
        if let Some(account) = app.session.worlds.active_account().cloned() {
            match begin_line_draft(app, account, &current, screen, modifiers) {
                Ok(draft) => {
                    app.ui.world.line_draft = Some(Box::new(draft));
                    app.ui.world.message = None;
                    ui.ctx().request_repaint();
                }
                Err(error) => app.ui.world.message = Some(error),
            }
        }
    } else if !reviewing && let Some(kind) = app.ui.world.tool.shape_kind() {
        if let Some(account) = app.session.worlds.active_account().cloned() {
            match begin_shape_draft(app, account, &current, kind, screen, modifiers) {
                Ok(draft) => {
                    app.ui.world.shape_draft = Some(Box::new(draft));
                    app.ui.world.message = None;
                    ui.ctx().request_repaint();
                }
                Err(error) => app.ui.world.message = Some(error),
            }
        }
    } else if !reviewing && app.ui.world.tool == WorldTool::Blender {
        if let Some(account) = app.session.worlds.active_account().cloned() {
            if let Err(error) = begin_world_blender(app, account, &current, screen, now, pen, ui.ctx().pixels_per_point()) {
                app.ui.world.message = Some(error);
            } else {
                ui.ctx().request_repaint();
            }
        }
    } else if !reviewing && let Some(account) = app.session.worlds.active_account().cloned() {
        let shift_chain = modifiers.shift && button == egui::PointerButton::Primary;
        match begin_world_draft(app, account, &current, screen, now, pen, shift_chain) {
            Ok(draft) => {
                app.ui.world.draft = Some(Box::new(draft));
                app.ui.world.message = None;
                app.ui.world.cursor_toast = None;
                moved_draft = true;
            }
            Err(error) => {
                if error == ALPHA_LOCK_ERASER_TOAST {
                    app.ui.world.cursor_toast = Some((error.clone(), pos, web_time::Instant::now()));
                }
                app.ui.world.message = Some(error);
            }
        }
    }
    if app.session.worlds.tour_playback.is_some() {
        run(app, "komaphone.world.tour.control", json!({"state":"cancel"}));
    }
    if app.session.worlds.flight.is_some() {
        run(app, "komaphone.world.flight", json!({"state":"cancel"}));
    }
    moved_draft
}

fn apply_world_brush_resize(app: &mut PhotocraftApp, resize: WorldBrushResize, pos: egui::Pos2) {
    let dx = f64::from(pos.x - resize.anchor[0]);
    let dy = f64::from(pos.y - resize.anchor[1]);
    let (new_size, new_vert) = crate::brush_resize::resized((resize.start_size, resize.start_hardness), dx, dy, 1.0);
    let new_size = new_size.clamp(1.0, photocraft_paint::MAX_BRUSH_SIZE);
    let new_vert = new_vert.clamp(0.0, 1.0);
    if app.ui.world.tool == WorldTool::Line {
        if (app.ui.world.line.weight - new_size).abs() <= f32::EPSILON && (app.ui.world.line.opacity - new_vert).abs() <= f32::EPSILON {
            return;
        }
        app.ui.world.line.weight = new_size;
        app.ui.world.line.opacity = new_vert;
        refresh_locked_line_width(app);
        return;
    }
    if app.ui.world.tool.is_shape() {
        if (app.ui.world.shape.stroke_width - new_size).abs() <= f32::EPSILON && (app.ui.world.shape.opacity - new_vert).abs() <= f32::EPSILON {
            return;
        }
        app.ui.world.shape.stroke_width = new_size;
        app.ui.world.shape.opacity = new_vert;
        refresh_locked_shape_width(app);
        return;
    }
    let unchanged = {
        let brush = &app.session.tools.brush;
        brush.size == new_size && if resize.vary_hardness { brush.hardness == new_vert } else { brush.opacity == new_vert }
    };
    if unchanged {
        return;
    }
    let key = WORLD_BRUSH_RESIZE_KEY.load(Ordering::Relaxed);
    let brush_patch = if resize.vary_hardness { json!({ "size": new_size, "hardness": new_vert }) } else { json!({ "size": new_size, "opacity": new_vert }) };
    if app.run("tools.setBrush", json!({ "brush": brush_patch, "coalesce": format!("world-brush-resize:{key}") })).is_err() {
        let brush = &mut app.session.tools.brush;
        brush.size = new_size;
        if resize.vary_hardness {
            brush.hardness = new_vert;
        } else {
            brush.opacity = new_vert;
        }
        app.session.tools.brush_changed();
    }
    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
    refresh_locked_width_from_brush(app);
}

fn can_start_secondary_press(app: &PhotocraftApp, reviewing: bool, modifiers: egui::Modifiers) -> bool {
    let tool_ok = match app.ui.world.tool {
        WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser | WorldTool::Blender => true,
        WorldTool::Line | WorldTool::Rectangle | WorldTool::Triangle | WorldTool::Ellipse => crate::brush_resize::is_right_gesture(modifiers),
        WorldTool::Fill | WorldTool::Eyedropper | WorldTool::Pan => false,
    };
    tool_ok
        && !app.ui.world.tools.pan
        && !reviewing
        && !app.ui.world.unfinished()
        && app.ui.world.pan.is_none()
        && app.ui.world.dismiss_pointer.is_none()
        && !crate::komaphone_quick_wheel::should_block_canvas_press(app)
}

fn can_start_canvas_press(app: &PhotocraftApp, button: egui::PointerButton) -> bool {
    matches!(button, egui::PointerButton::Primary | egui::PointerButton::Middle)
        && !(button == egui::PointerButton::Primary && crate::komaphone_quick_wheel::should_block_canvas_press(app))
        && !app.ui.world.unfinished()
        && app.ui.world.pan.is_none()
        && app.ui.world.brush_resize.is_none()
        && app.ui.world.dismiss_pointer.is_none()
}

fn can_navigate_wheel(app: &PhotocraftApp, ctx: &egui::Context, response: &egui::Response) -> bool {
    response.hovered()
        && !egui::Popup::is_any_open(ctx)
        && !app.ui.world.popup_open_at_frame_start
        && app.ui.world.dismiss_pointer.is_none()
        && !app.ui.world.unfinished()
        && app.ui.world.pan.is_none()
        && app.ui.world.brush_resize.is_none()
}

fn handle_secondary_press(app: &mut PhotocraftApp, ui: &egui::Ui, pos: egui::Pos2, modifiers: egui::Modifiers) {
    if crate::brush_resize::is_right_gesture(modifiers) {
        sync_world_tool(app);
        if app.ui.world.tool == WorldTool::Line {
            app.ui.world.brush_resize = Some(WorldBrushResize {
                anchor: [pos.x, pos.y],
                start_size: app.ui.world.line.weight,
                start_hardness: app.ui.world.line.opacity,
                vary_hardness: false,
            });
            ui.ctx().request_repaint();
            return;
        }
        if app.ui.world.tool.is_shape() {
            app.ui.world.brush_resize = Some(WorldBrushResize {
                anchor: [pos.x, pos.y],
                start_size: app.ui.world.shape.stroke_width,
                start_hardness: app.ui.world.shape.opacity,
                vary_hardness: false,
            });
            ui.ctx().request_repaint();
            return;
        }
        let vary_hardness = app.session.prefs().tools.vary_round_brush_hardness_on_hud;
        let brush = &app.session.tools.brush;
        WORLD_BRUSH_RESIZE_KEY.fetch_add(1, Ordering::Relaxed);
        app.ui.world.brush_resize = Some(WorldBrushResize {
            anchor: [pos.x, pos.y],
            start_size: brush.size,
            start_hardness: if vary_hardness { brush.hardness } else { brush.opacity },
            vary_hardness,
        });
        ui.ctx().request_repaint();
    } else {
        app.ui.world.brush_resize = None;
        sync_world_tool(app);
        crate::brush_picker::close(&mut app.ui);
        crate::komaphone_quick_wheel::open(app, ui.ctx(), [pos.x, pos.y], crate::komaphone_quick_wheel::QuickWheelTarget::World);
    }
}

fn commit_pointer_camera(app: &mut PhotocraftApp, ctx: &egui::Context, view: &Viewport, camera: &Camera, now: f64) {
    if *camera != view.camera {
        app.ui.world.cursor_toast = None;
        if run(app, "komaphone.world.camera", json!({"camera":camera,"persist":false})) {
            app.ui.world.view_save_due = Some(now + 0.30);
            ctx.request_repaint();
        }
    }
}

fn set_vector_draft_reposition(app: &mut PhotocraftApp, ctx: &egui::Context, pressed: bool) {
    if let Some(ld) = app.ui.world.line_draft.as_deref_mut() {
        ld.reposition = pressed;
        ctx.request_repaint();
    }
    if let Some(sd) = app.ui.world.shape_draft.as_deref_mut() {
        sd.reposition = pressed;
        ctx.request_repaint();
    }
}

fn set_vector_draft_modifiers(app: &mut PhotocraftApp, ctx: &egui::Context, modifiers: egui::Modifiers) {
    if let Some(ld) = app.ui.world.line_draft.as_deref_mut() {
        ld.modifiers = modifiers;
        ctx.request_repaint();
    }
    if let Some(sd) = app.ui.world.shape_draft.as_deref_mut() {
        sd.modifiers = modifiers;
        ctx.request_repaint();
    }
}

fn move_vector_drafts(app: &mut PhotocraftApp, ctx: &egui::Context, screen: [f64; 2]) {
    if app.ui.world.line_draft.is_some() {
        let same_scope = app.ui.world.line_draft.as_deref().is_some_and(|ld| {
            app.session.worlds.active_account() == Some(&ld.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == ld.canvas)
        });
        if same_scope && let Some(ld) = app.ui.world.line_draft.as_deref_mut() {
            ld.move_pointer(screen);
        } else {
            app.ui.world.line_draft = None;
        }
        ctx.request_repaint();
    }
    if app.ui.world.shape_draft.is_some() {
        let same_scope = app.ui.world.shape_draft.as_deref().is_some_and(|sd| {
            app.session.worlds.active_account() == Some(&sd.account) && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == sd.canvas)
        });
        if same_scope && let Some(sd) = app.ui.world.shape_draft.as_deref_mut() {
            sd.move_pointer(screen);
        } else {
            app.ui.world.shape_draft = None;
        }
        ctx.request_repaint();
    }
}

fn release_vector_drafts(app: &mut PhotocraftApp, ctx: &egui::Context, screen: [f64; 2], modifiers: egui::Modifiers) {
    if let Some(mut ld) = app.ui.world.line_draft.take() {
        ld.modifiers = modifiers;
        ld.move_pointer(screen);
        finish_line_draft(app, *ld, ctx.pixels_per_point());
        ctx.request_repaint();
    }
    if let Some(mut sd) = app.ui.world.shape_draft.take() {
        sd.modifiers = modifiers;
        sd.move_pointer(screen);
        finish_shape_draft(app, *sd, ctx.pixels_per_point());
        ctx.request_repaint();
    }
}

pub(super) fn pointer(app: &mut PhotocraftApp, ui: &mut egui::Ui, rect: Rect, response: &egui::Response, view: &Viewport) {
    let (events, now) = ui.input(|i| (i.events.clone(), i.time));
    app.stylus.update_for_frame(app.frame, &events);
    let pen = app.stylus.sample().unwrap_or_default();
    let mut space = events
        .iter()
        .find_map(|event| match event {
            egui::Event::Key { key: egui::Key::Space, pressed, repeat: false, .. } => Some(!pressed),
            _ => None,
        })
        .unwrap_or_else(|| ui.input(|i| i.key_down(egui::Key::Space)));
    let reviewing = app.session.worlds.active.as_ref().is_some_and(|a| a.viewer.review.as_ref().is_some_and(|r| r.interval.is_some()));
    let mut camera = view.camera.clone();
    let mut moved_draft = false;
    let screen = |position: egui::Pos2| [f64::from(position.x - rect.left()), f64::from(position.y - rect.top())];
    for event in events {
        if let egui::Event::PointerButton { pos, button, pressed: true, .. } = event
            && matches!(button, egui::PointerButton::Primary | egui::PointerButton::Middle | egui::PointerButton::Secondary)
            && response.enabled()
            && rect.intersect(ui.clip_rect()).contains(pos)
            && ui.ctx().layer_id_at(pos) == Some(response.layer_id)
        {
            ui.ctx().memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            if egui::Popup::is_any_open(ui.ctx()) || app.ui.world.popup_open_at_frame_start {
                egui::Popup::close_all(ui.ctx());
                app.ui.world.popup_open_at_frame_start = false;
                app.ui.world.dismiss_pointer = Some(button);
                ui.ctx().request_repaint();
                continue;
            }
        }
        match event {
            egui::Event::Key { key: egui::Key::Space, pressed, .. } => {
                space = pressed;
                set_vector_draft_reposition(app, ui.ctx(), pressed);
            }
            egui::Event::Key { key: egui::Key::Escape, pressed: true, .. } if app.ui.world.line_draft.is_some() || app.ui.world.shape_draft.is_some() => {
                app.ui.world.line_draft = None;
                app.ui.world.shape_draft = None;
                ui.ctx().request_repaint();
            }
            egui::Event::ModifiersChanged(modifiers) => set_vector_draft_modifiers(app, ui.ctx(), modifiers),
            egui::Event::PointerButton { pos, button: egui::PointerButton::Secondary, pressed: true, modifiers }
                if can_start_secondary_press(app, reviewing, modifiers)
                    && response.enabled()
                    && rect.intersect(ui.clip_rect()).contains(pos)
                    && ui.ctx().layer_id_at(pos) == Some(response.layer_id) =>
            {
                handle_secondary_press(app, ui, pos, modifiers);
            }
            egui::Event::PointerButton { pos, button, pressed: true, modifiers }
                if can_start_canvas_press(app, button)
                    && response.enabled()
                    && rect.intersect(ui.clip_rect()).contains(pos)
                    && ui.ctx().layer_id_at(pos) == Some(response.layer_id) =>
            {
                moved_draft |= handle_canvas_press(app, ui, rect, view, &camera, pos, button, modifiers, space, reviewing, now, pen);
            }
            egui::Event::PointerMoved(pos) => {
                if let Some(resize) = app.ui.world.brush_resize {
                    apply_world_brush_resize(app, resize, pos);
                    ui.ctx().request_repaint();
                } else {
                    let s = screen(pos);
                    move_vector_drafts(app, ui.ctx(), s);
                    moved_draft |= move_to(app, s, now, pen, &mut camera);
                    if move_blender(app, s, now, pen) {
                        ui.ctx().request_repaint();
                    }
                }
            }
            egui::Event::PointerButton { pos, button, pressed: false, modifiers } => {
                if app.ui.world.dismiss_pointer == Some(button) {
                    app.ui.world.dismiss_pointer = None;
                    continue;
                }
                let s = screen(pos);
                if button == egui::PointerButton::Secondary
                    && let Some(resize) = app.ui.world.brush_resize.take()
                {
                    apply_world_brush_resize(app, resize, pos);
                    ui.ctx().request_repaint();
                }
                if app.ui.world.pan.as_ref().is_some_and(|pan| pan.button == button) {
                    move_to(app, s, now, pen, &mut camera);
                    app.ui.world.pan = None;
                }
                if button == egui::PointerButton::Primary {
                    release_vector_drafts(app, ui.ctx(), s, modifiers);
                }
                if button == egui::PointerButton::Primary && app.ui.world.draft.as_ref().is_some_and(|d| d.drawing) {
                    move_to(app, s, now, pen, &mut camera);
                    finish(app);
                    moved_draft = true;
                }
                if button == egui::PointerButton::Primary && app.ui.world.blender_active {
                    let _ = move_blender(app, s, now, pen);
                    finish_blender(app);
                    ui.ctx().request_repaint();
                }
            }
            egui::Event::PointerGone | egui::Event::WindowFocused(false) => {
                app.ui.world.dismiss_pointer = None;
                app.ui.world.pan = None;
                app.ui.world.brush_resize = None;
                app.ui.world.line_draft = None;
                app.ui.world.shape_draft = None;
                finish(app);
                finish_blender(app);
            }
            egui::Event::MouseWheel { unit, delta, modifiers, .. } if can_navigate_wheel(app, ui.ctx(), response) => {
                if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                    let factor = match unit {
                        egui::MouseWheelUnit::Point => 1.0,
                        egui::MouseWheelUnit::Line => 40.0,
                        egui::MouseWheelUnit::Page => f64::from(view.height),
                    };
                    let result = if modifiers.alt {
                        coordinates::pan(&camera, [f64::from(delta.x) * factor, f64::from(delta.y) * factor])
                    } else {
                        coordinates::zoom_at(
                            &Viewport { camera: camera.clone(), ..view.clone() },
                            screen(pos),
                            (f64::from(delta.y).mul_add(factor, 0.0).clamp(-4096.0, 4096.0) * 0.0025).exp(),
                        )
                    };
                    match result {
                        Ok(value) => camera = value,
                        Err(error) => app.ui.world.message = Some(error.to_string()),
                    }
                }
            }
            egui::Event::Zoom(factor) if can_navigate_wheel(app, ui.ctx(), response) => {
                if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                    match coordinates::zoom_at(&Viewport { camera: camera.clone(), ..view.clone() }, screen(pos), f64::from(factor)) {
                        Ok(value) => camera = value,
                        Err(error) => app.ui.world.message = Some(error.to_string()),
                    }
                }
            }
            _ => {}
        }
    }
    if !moved_draft
        && let Some(draft) = app.ui.world.draft.as_mut()
        && draft.drawing
        && draft.brush.as_deref().is_some_and(brush_wants_time)
        && app.session.worlds.active_account() == Some(&draft.account)
        && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == draft.stroke.viewport.camera.canvas)
    {
        if ((now - draft.last_tick_time) * 1000.0) >= 16.0
            && draft.stroke.points.len() < scene::MAX_POINTS
            && let Some(&last_point) = draft.stroke.points.last()
        {
            let min_time = draft.samples.last().map_or(0.0, |s| s.time_ms);
            let mut s = pen_sample(pen, ((now - draft.start_time).max(0.0)) * 1000.0);
            s.time_ms = s.time_ms.max(min_time);
            draft.stroke.points.push(last_point);
            draft.samples.push(s);
            draft.last_tick_time = now;
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    commit_pointer_camera(app, ui.ctx(), view, &camera, now);
    presence(app, ui, rect, &Viewport { camera, ..view.clone() });
}
fn move_to(app: &mut PhotocraftApp, point: [f64; 2], now: f64, pen: crate::stylus::PenSample, camera: &mut Camera) -> bool {
    let mut appended = false;
    if let Some(draft) = app.ui.world.draft.as_mut()
        && draft.drawing
    {
        if app.session.worlds.active_account() != Some(&draft.account)
            || app.session.worlds.active.as_ref().is_none_or(|a| a.info.canvas != draft.stroke.viewport.camera.canvas)
        {
            draft.drawing = false;
            app.ui.world.message = Some("Return to the original account and canvas to save this unfinished stroke.".into());
            return false;
        }
        let prev_len = draft.stroke.points.len();
        if let Err(error) = crate::komaphone_stroke_draft::append_draft(&mut draft.stroke, point) {
            draft.stroke.warning = Some(error.clone());
            app.ui.world.message = Some(error);
        } else if draft.stroke.points.len() > prev_len {
            let min_time = draft.samples.last().map_or(0.0, |s| s.time_ms);
            let mut s = pen_sample(pen, ((now - draft.start_time).max(0.0)) * 1000.0);
            s.time_ms = s.time_ms.max(min_time);
            draft.samples.push(s);
            draft.last_screen = point;
            draft.last_tick_time = now;
            appended = true;
        }
    }
    if let Some(pan) = &app.ui.world.pan {
        match coordinates::pan(&pan.camera, [point[0] - pan.start[0], point[1] - pan.start[1]]) {
            Ok(value) => *camera = value,
            Err(error) => app.ui.world.message = Some(error.to_string()),
        }
    }
    appended
}
pub(super) fn finish(app: &mut PhotocraftApp) {
    let Some(mut draft) = app.ui.world.draft.take() else { return };
    draft.drawing = false;
    if draft.submitted {
        app.ui.world.draft = Some(draft);
        return;
    }
    if app.session.worlds.active_account() != Some(&draft.account)
        || app.session.worlds.active.as_ref().is_none_or(|a| a.info.canvas != draft.stroke.viewport.camera.canvas)
    {
        app.ui.world.message = Some("Return to the original account and canvas to save this unfinished stroke.".into());
        app.ui.world.draft = Some(draft);
        return;
    }
    let canvas = draft.stroke.viewport.camera.canvas;
    if should_suppress_noop_alpha_or_erase_commit(app, canvas, draft.layer, draft.preserve_alpha, draft.stroke.erase, || {
        let probe_stroke = scene::Stroke {
            id: draft.id,
            canvas,
            owner: draft.account.profile,
            revision: 0,
            layer: draft.layer,
            anchor: draft.stroke.anchor,
            points: draft.stroke.points.clone(),
            width: draft.stroke.width,
            color: draft.stroke.color,
            erase: draft.stroke.erase,
            brush: draft.brush.clone(),
            samples: None,
            preserve_alpha: draft.preserve_alpha,
        };
        scene::spatial::stroke_world_rect(&probe_stroke).ok()
    }) {
        // Drop suppressed no-op draft cleanly without re-inserting `submitted = false` into
        // `app.ui.world.draft` (preventing stranded-draft lockout) and remain silent (`EW24-07`).
        return;
    }
    let stroke = &draft.stroke;
    let attach_samples = draft.samples.len() == stroke.points.len() && samples_needed(draft.brush.as_deref(), &draft.samples);
    let mut payload = json!({
        "id": draft.id,
        "canvas": stroke.viewport.camera.canvas,
        "anchor": stroke.anchor,
        "points": stroke.points,
        "width": stroke.width,
        "color": stroke.color,
        "erase": stroke.erase,
        "layer": draft.layer,
        "preserve_alpha": draft.preserve_alpha,
    });
    if let Some(brush) = &draft.brush {
        payload["brush"] = json!(brush);
    }
    if attach_samples {
        payload["samples"] = json!(draft.samples);
    }
    draft.submitted = run(app, "komaphone.world.stroke", payload);
    if draft.submitted
        && let Some(&last_local) = draft.stroke.points.last()
        && let Ok(world_pt) = coordinates::point(&draft.stroke.anchor, last_local)
    {
        let pressure = draft.samples.last().map_or(1.0, |s| s.pressure);
        app.ui.world.last_stroke_end = Some((draft.stroke.viewport.camera.canvas, draft.layer, world_pt, pressure));
    }
    if let Some(warning) = &draft.stroke.warning {
        app.ui.world.message = Some(warning.clone());
    }
    // Keep the only input copy until the worker confirms the SQLite commit.
    app.ui.world.draft = Some(draft);
}
fn presence(app: &mut PhotocraftApp, ui: &egui::Ui, rect: Rect, view: &Viewport) {
    if app.session.worlds.is_local() || !app.session.worlds.available() || !app.session.worlds.connected() || app.session.worlds.active.is_none() {
        app.ui.world.last_presence = None;
        return;
    }
    // Sample the latest input on every real frame. The bounded native worker
    // alone controls network cadence, so a second UI timer cannot stale a draft.
    let cursor = ui
        .input(|i| i.pointer.hover_pos())
        .filter(|position| rect.contains(*position))
        .and_then(|position| coordinates::screen_to_point(view, [f64::from(position.x - rect.left()), f64::from(position.y - rect.top())]).ok());
    let mut preview = Vec::new();
    let mut style = None;
    if let Some(draft) = &app.ui.world.draft
        && app.session.worlds.account.as_ref() == Some(&draft.account)
        && draft.stroke.viewport.camera.canvas == view.camera.canvas
    {
        let points = &draft.stroke.points;
        let include_samples = draft.samples.len() == points.len() && samples_needed(draft.preview_brush.as_deref(), &draft.samples);
        let mut preview_samples = if include_samples { Some(Vec::new()) } else { None };
        let count = points.len().min(128);
        for n in 0..count {
            let index = if count <= 1 { 0 } else { n.saturating_mul(points.len().saturating_sub(1)) / (count - 1) };
            if let Some(point) = points.get(index) {
                preview.push(*point);
                if let (Some(dest), Some(sample)) = (preview_samples.as_mut(), draft.samples.get(index)) {
                    dest.push(*sample);
                }
            }
        }
        style = Some(scene::world_protocol::PreviewStyle {
            id: draft.id,
            anchor: draft.stroke.anchor,
            width: draft.stroke.width,
            color: draft.stroke.color,
            erase: draft.stroke.erase,
            brush: draft.preview_brush.clone(),
            samples: preview_samples,
            layer: draft.layer,
            preserve_alpha: draft.preserve_alpha,
        });
    } else if let Some(ld) = app.ui.world.line_draft.as_deref()
        && ld.options.uses_stroke()
        && ld.is_long_enough()
        && app.session.worlds.account.as_ref() == Some(&ld.account)
        && ld.canvas == view.camera.canvas
    {
        let end = ld.effective_end_screen();
        let to_local = |pt: [f64; 2]| coordinates::screen_to_point(&ld.viewport, pt).and_then(|wp| coordinates::local_at(&ld.anchor, wp)).ok();
        if let (Some(p0), Some(p1)) = (to_local(ld.start_screen), to_local(end))
            && p0.iter().chain(p1.iter()).all(|v| v.is_finite() && v.abs() <= scene::MAX_STROKE_LOCAL)
            && let Ok(brush) = line_stroke_brush(ld, true)
        {
            let color = if brush.is_some() { ld.color } else { scene::Srgba { rgba: [ld.color.rgba[0], ld.color.rgba[1], ld.color.rgba[2], 1.0] } };
            preview.push(p0);
            preview.push(p1);
            style = Some(scene::world_protocol::PreviewStyle {
                id: ld.id,
                anchor: ld.anchor,
                width: ld.width_local,
                color,
                erase: false,
                brush,
                samples: None,
                layer: ld.layer,
                preserve_alpha: ld.preserve_alpha,
            });
        }
    }
    const PRESENCE_IDLE_HEARTBEAT_SECS: f64 = 1.0;
    let now = ui.input(|i| i.time);
    let (epoch, active_layer) = app.session.worlds.active.as_ref().map_or((0, 0), |a| (a.info.epoch, a.viewer.active_layer));
    if let Some(prev) = app.ui.world.last_presence.as_deref() {
        let elapsed = now - prev.dispatched_at;
        if elapsed.is_finite()
            && (0.0..PRESENCE_IDLE_HEARTBEAT_SECS).contains(&elapsed)
            && prev.epoch == epoch
            && prev.active_layer == active_layer
            && prev.camera == view.camera
            && prev.cursor == cursor
            && prev.preview == preview
            && prev.style == style
        {
            return;
        }
    }
    let ok = app
        .run("komaphone.world.presence", json!({"camera": view.camera, "preview": preview, "cursor": cursor, "stroke": style, "active_layer": active_layer}))
        .is_ok();
    if ok {
        app.ui.world.last_presence =
            Some(Box::new(super::LastPresenceState { epoch, camera: view.camera.clone(), cursor, preview, style, active_layer, dispatched_at: now }));
    } else {
        app.ui.world.last_presence = None;
    }
}
