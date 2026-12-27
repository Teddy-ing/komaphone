use super::{CanvasUi, Gesture, run, set_error};
use crate::PhotocraftApp;
use crate::komaphone_stroke_draft::{DraftStroke, append_draft};
use egui::{Pos2, Rect};
use photocraft_engine::scene::{Camera, Srgba, Viewport, coordinates};
use serde_json::json;

pub(super) fn pointer(app: &mut PhotocraftApp, ui: &mut egui::Ui, rect: Rect, response: &egui::Response, viewport: &Viewport) {
    if app.ui.canvas.close_prompt {
        return;
    }
    if app.ui.canvas.unsaved_stroke.is_some() && matches!(app.ui.canvas.gesture, Some(Gesture::Draw(_))) {
        return;
    }
    let (events, space_at_end) = ui.input(|input| (input.events.clone(), input.key_down(egui::Key::Space)));
    let mut space = events
        .iter()
        .find_map(|event| match event {
            egui::Event::Key { key: egui::Key::Space, pressed, repeat: false, .. } => Some(!pressed),
            _ => None,
        })
        .unwrap_or(space_at_end);
    let pressed = events
        .iter()
        .any(|event| matches!(event, egui::Event::PointerButton { button: egui::PointerButton::Primary | egui::PointerButton::Middle, pressed: true, .. }));
    let popup_open = egui::Popup::is_any_open(ui.ctx()) || app.ui.canvas.popup_open_at_frame_start;
    if app.ui.canvas.gesture.is_none() && app.ui.canvas.dismiss_pointer.is_none() && !popup_open && response.hovered() && !pressed {
        wheel(app, ui, rect, viewport);
    }
    let same_canvas = app.ui.canvas.gesture.as_ref().is_none_or(|gesture| match gesture {
        Gesture::Draw(draft) => draft.viewport.camera.canvas == viewport.camera.canvas,
        Gesture::Pan { camera, .. } => camera.canvas == viewport.camera.canvas,
    });
    if !same_canvas {
        app.ui.canvas.cancel_gesture_for_switch();
        return;
    }

    // A native frame can contain many actual positions, including a complete
    // press/move/release gesture. The final PointerState position loses that
    // ordering and turns curved motion into chords. Keep the measured events;
    // append_draft still bounds the saved samples and local coordinate extent.
    let mut pending_camera: Option<Camera> = None;
    for event in events {
        if let egui::Event::PointerButton { pos, button, pressed: true, .. } = event
            && matches!(button, egui::PointerButton::Primary | egui::PointerButton::Middle | egui::PointerButton::Secondary)
            && response.enabled()
            && rect.intersect(ui.clip_rect()).contains(pos)
            && ui.ctx().layer_id_at(pos) == Some(response.layer_id)
            && (egui::Popup::is_any_open(ui.ctx()) || app.ui.canvas.popup_open_at_frame_start)
        {
            egui::Popup::close_all(ui.ctx());
            app.ui.canvas.popup_open_at_frame_start = false;
            app.ui.canvas.dismiss_pointer = Some(button);
            ui.ctx().request_repaint();
            continue;
        }
        match event {
            egui::Event::Key { key: egui::Key::Space, pressed, .. } => space = pressed,
            egui::Event::PointerButton { pos, button, pressed: true, .. }
                if matches!(button, egui::PointerButton::Primary | egui::PointerButton::Middle)
                    && app.ui.canvas.gesture.is_none()
                    && app.ui.canvas.dismiss_pointer.is_none()
                    && app.ui.canvas.unsaved_stroke.is_none()
                    && response.enabled()
                    && rect.intersect(ui.clip_rect()).contains(pos)
                    && ui.ctx().layer_id_at(pos) == Some(response.layer_id) =>
            {
                run(app, "komaphone.canvas.flight", json!({"state":"cancel"}));
                let point = [f64::from(pos.x - rect.left()), f64::from(pos.y - rect.top())];
                let mut view = viewport.clone();
                if let Some(camera) = &pending_camera {
                    view.camera = camera.clone();
                }
                if app.ui.canvas.pan || space || button == egui::PointerButton::Middle {
                    app.ui.canvas.gesture = Some(Gesture::Pan { camera: view.camera, start: point, button });
                } else {
                    match begin_draft(&app.ui.canvas, &view, point) {
                        Ok(draft) => app.ui.canvas.gesture = Some(Gesture::Draw(draft)),
                        Err(error) => set_error(app, error),
                    }
                }
            }
            egui::Event::PointerMoved(pos) => move_pointer(app, rect, pos, &mut pending_camera),
            egui::Event::PointerButton { pos, button, pressed: false, .. } => {
                if app.ui.canvas.dismiss_pointer == Some(button) {
                    app.ui.canvas.dismiss_pointer = None;
                    continue;
                }
                let ends_gesture = match &app.ui.canvas.gesture {
                    Some(Gesture::Draw(_)) => button == egui::PointerButton::Primary,
                    Some(Gesture::Pan { button: held, .. }) => button == *held,
                    None => false,
                };
                if ends_gesture {
                    // Release coordinates need not be preceded by PointerMoved.
                    move_pointer(app, rect, pos, &mut pending_camera);
                    finish_pointer(app);
                }
            }
            // Do not connect a later re-entry to an interrupted stroke. Save the
            // valid prefix; a refused save keeps the usual recoverable draft.
            egui::Event::PointerGone | egui::Event::WindowFocused(false) => {
                app.ui.canvas.dismiss_pointer = None;
                finish_pointer(app);
            }
            _ => {}
        }
    }

    // Camera motion only needs its latest measured position. Coalesce its
    // command dispatch and viewport refresh while retaining all drawing samples.
    if let Some(camera) = pending_camera {
        run(app, "komaphone.canvas.camera", json!({"camera":camera}));
    }
}

fn move_pointer(app: &mut PhotocraftApp, rect: Rect, position: Pos2, pending_camera: &mut Option<Camera>) {
    let Some(mut gesture) = app.ui.canvas.gesture.take() else { return };
    let point = [f64::from(position.x - rect.left()), f64::from(position.y - rect.top())];
    match &mut gesture {
        Gesture::Draw(draft) => {
            if let Err(error) = append_draft(draft, point) {
                draft.warning = Some(error.clone());
                set_error(app, error);
            }
        }
        Gesture::Pan { camera, start, .. } => match coordinates::pan(camera, [point[0] - start[0], point[1] - start[1]]) {
            Ok(camera) => *pending_camera = Some(camera),
            Err(error) => set_error(app, error.to_string()),
        },
    }
    app.ui.canvas.gesture = Some(gesture);
}

fn finish_pointer(app: &mut PhotocraftApp) {
    if let Some(Gesture::Draw(draft)) = app.ui.canvas.gesture.take()
        && !commit(app, &draft)
    {
        app.ui.canvas.unsaved_stroke = Some(draft);
    }
}

pub(super) fn wheel(app: &mut PhotocraftApp, ui: &egui::Ui, rect: Rect, viewport: &Viewport) {
    let events = ui.input(|input| input.events.clone());
    let Some(position) = ui.input(|input| input.pointer.hover_pos()) else { return };
    let screen = [f64::from(position.x - rect.left()), f64::from(position.y - rect.top())];
    let mut current = viewport.clone();
    let mut error = None;
    for event in events {
        let camera = match event {
            egui::Event::MouseWheel { unit, delta, modifiers, .. } => {
                let multiplier = match unit {
                    egui::MouseWheelUnit::Point => 1.0,
                    egui::MouseWheelUnit::Line => 40.0,
                    egui::MouseWheelUnit::Page => f64::from(current.height),
                };
                let dx = f64::from(delta.x) * multiplier;
                let dy = f64::from(delta.y) * multiplier;
                if modifiers.alt {
                    coordinates::pan(&current.camera, [dx, dy])
                } else {
                    coordinates::zoom_at(&current, screen, (dy.clamp(-4096.0, 4096.0) * 0.0025).exp())
                }
            }
            egui::Event::Zoom(factor) => coordinates::zoom_at(&current, screen, f64::from(factor)),
            _ => continue,
        };
        match camera {
            Ok(camera) => current.camera = camera,
            Err(failure) => error = Some(failure.to_string()),
        }
    }
    if current.camera != viewport.camera {
        run(app, "komaphone.canvas.camera", json!({"camera":current.camera}));
    }
    if let Some(error) = error {
        set_error(app, error);
    }
}

pub(crate) fn oversized_stroke_message(lock_width: bool) -> &'static str {
    if lock_width {
        "This thickness exceeds the canvas stroke limit at this scale. Unlock thickness, reduce the brush size, or zoom out."
    } else {
        "This thickness exceeds the canvas stroke limit at this scale. Reduce the brush size or zoom in."
    }
}

pub(crate) fn begin_draft(state: &CanvasUi, viewport: &Viewport, screen: [f64; 2]) -> Result<DraftStroke, String> {
    let width = if state.lock_width {
        state.locked_width.as_ref().map_or(state.brush_width / viewport.camera.zoom, |lock| {
            lock.local * 100.0_f64.powi(i32::from(viewport.camera.region.depth) - i32::from(lock.depth))
        })
    } else {
        state.brush_width / viewport.camera.zoom
    };
    if !width.is_finite() || width <= 0.0 || width > 2048.0 {
        return Err(oversized_stroke_message(state.lock_width).into());
    }
    // Pick the pointer's region automatically; the camera may be several regions
    // away from a screen edge when zoomed out. A visible starting point must not
    // exhaust the stroke's local-coordinate budget merely because of that offset.
    let start = coordinates::screen_to_point(viewport, screen).map_err(|error| error.to_string())?;
    let anchor =
        coordinates::target(viewport.camera.canvas, start, viewport.camera.region.depth, viewport.camera.zoom).map_err(|error| error.to_string())?.region;
    let mut draft =
        DraftStroke { viewport: viewport.clone(), anchor, points: Vec::new(), width, color: Srgba { rgba: state.color }, erase: state.erase, warning: None };
    append_draft(&mut draft, screen)?;
    Ok(draft)
}

pub(super) fn commit(app: &mut PhotocraftApp, draft: &DraftStroke) -> bool {
    let accepted = run(
        app,
        "komaphone.canvas.stroke",
        json!({"canvas":draft.viewport.camera.canvas,"anchor":draft.anchor,"points":draft.points,"width":draft.width,"color":draft.color,"erase":draft.erase}),
    );
    if accepted && let Some(warning) = &draft.warning {
        set_error(app, warning.clone());
    }
    accepted
}

pub(crate) fn can_retry_retained(app: &PhotocraftApp) -> bool {
    !app.session.canvases.busy()
        && app
            .ui
            .canvas
            .unsaved_stroke
            .as_ref()
            .is_some_and(|draft| app.session.canvases.active.as_ref().is_some_and(|active| active.id == draft.viewport.camera.canvas))
}

pub(crate) fn retry_retained(app: &mut PhotocraftApp) -> bool {
    if !can_retry_retained(app) {
        return false;
    }
    let Some(draft) = app.ui.canvas.unsaved_stroke.clone() else { return false };
    if !commit(app, &draft) {
        return false;
    }
    app.ui.canvas.unsaved_stroke = None;
    app.ui.canvas.cancel_gesture_for_switch();
    true
}
