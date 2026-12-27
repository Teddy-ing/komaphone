use super::input::begin_draft;
use super::*;
use crate::komaphone_stroke_draft::MAX_FRAME_SAMPLES;
use crate::komaphone_stroke_draft::append_draft;
use egui::Rect;
use photocraft_engine::scene::{Srgba, coordinates};

fn viewport() -> Viewport {
    Viewport { camera: coordinates::home(CanvasId::new("11111111111111111111111111111111").unwrap()), width: 1024, height: 768 }
}

fn pointer_fixture() -> (PhotocraftApp, egui::Context, Rect) {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.ui.canvas.open = true;
    app.session.canvases.camera = Some(viewport().camera);
    let ctx = egui::Context::default();
    let rect = pointer_frame(&mut app, &ctx, Vec::new(), 0.0);
    (app, ctx, rect)
}

fn pointer_frame(app: &mut PhotocraftApp, ctx: &egui::Context, events: Vec<egui::Event>, time: f64) -> Rect {
    ctx.run_ui(
        egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0))), events, time: Some(time), ..Default::default() },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| drawing_area(app, ui));
        },
    )
    .textures_delta
    .clear();
    crate::komaphone_workspace::control_rect(ctx, "canvas.drawing").unwrap()
}

fn pointer_button(pos: Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
    egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE }
}

fn screen_points(draft: &DraftStroke, rect: Rect) -> Vec<Pos2> {
    draft
        .points
        .iter()
        .map(|point| {
            let world = coordinates::point(&draft.anchor, *point).unwrap();
            let [x, y] = coordinates::point_to_screen(&draft.viewport, world).unwrap();
            rect.min + egui::vec2(x as f32, y as f32)
        })
        .collect()
}

#[test]
fn coalesced_pointer_events_keep_the_curve_and_release_endpoint() {
    let (mut app, ctx, rect) = pointer_fixture();
    let start = rect.center();
    let a = start + egui::vec2(12.0, -25.0);
    let b = start + egui::vec2(25.0, -12.0);
    let release = start + egui::vec2(40.0, 10.0);
    // A complete stroke arrives between paints. The release has no preceding
    // move at its position, and the later hover must not enter the stroke.
    pointer_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::PointerMoved(start),
            pointer_button(start, egui::PointerButton::Primary, true),
            egui::Event::PointerMoved(a),
            egui::Event::PointerMoved(b),
            pointer_button(release, egui::PointerButton::Primary, false),
            egui::Event::PointerMoved(start),
        ],
        0.1,
    );
    assert!(app.ui.canvas.gesture.is_none());
    let draft = app.ui.canvas.unsaved_stroke.as_ref().unwrap();
    assert_eq!(screen_points(draft, rect), vec![start, a, b, release]);
    assert!(app.ui.canvas.message.is_some(), "An unavailable store must retain the complete failed stroke");
}

#[test]
fn each_actual_move_survives_between_pointer_frames_without_duplicate_up() {
    let (mut app, ctx, rect) = pointer_fixture();
    let start = rect.center();
    pointer_frame(&mut app, &ctx, vec![pointer_button(start, egui::PointerButton::Primary, true)], 0.1);
    let positions = [start + egui::vec2(10.0, 10.0), start + egui::vec2(20.0, -10.0), start + egui::vec2(30.0, 10.0)];
    pointer_frame(&mut app, &ctx, positions.into_iter().map(egui::Event::PointerMoved).collect(), 0.2);
    let Some(Gesture::Draw(draft)) = &app.ui.canvas.gesture else { panic!("Missing active stroke") };
    assert_eq!(screen_points(draft, rect), [vec![start], positions.to_vec()].concat());
    pointer_frame(&mut app, &ctx, vec![pointer_button(positions[2], egui::PointerButton::Primary, false)], 0.3);
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref().unwrap().points.len(), 4);
}

#[test]
fn stroke_start_uses_press_position_even_when_release_is_outside_canvas() {
    let (mut app, ctx, rect) = pointer_fixture();
    let start = rect.center();
    let outside = egui::pos2(rect.right() + 20.0, start.y);
    pointer_frame(
        &mut app,
        &ctx,
        vec![pointer_button(start, egui::PointerButton::Primary, true), pointer_button(outside, egui::PointerButton::Primary, false)],
        0.1,
    );
    assert_eq!(screen_points(app.ui.canvas.unsaved_stroke.as_ref().unwrap(), rect), vec![start, outside]);
    let (mut app, ctx, rect) = pointer_fixture();
    let outside = egui::pos2(rect.left() - 20.0, rect.center().y);
    pointer_frame(
        &mut app,
        &ctx,
        vec![
            pointer_button(outside, egui::PointerButton::Primary, true),
            egui::Event::PointerMoved(rect.center()),
            pointer_button(rect.center(), egui::PointerButton::Primary, false),
        ],
        0.1,
    );
    assert!(app.ui.canvas.gesture.is_none());
    assert!(app.ui.canvas.unsaved_stroke.is_none(), "Dragging in from outside is not a drawing start");
}

#[test]
fn pointer_interruption_retains_prefix_and_does_not_bridge_reentry() {
    for interruption in [egui::Event::PointerGone, egui::Event::WindowFocused(false)] {
        let (mut app, ctx, rect) = pointer_fixture();
        let start = rect.center();
        let end = start + egui::vec2(30.0, -10.0);
        pointer_frame(&mut app, &ctx, vec![pointer_button(start, egui::PointerButton::Primary, true), egui::Event::PointerMoved(end), interruption], 0.1);
        assert!(app.ui.canvas.gesture.is_none());
        let retained = app.ui.canvas.unsaved_stroke.clone().unwrap();
        assert_eq!(screen_points(&retained, rect), vec![start, end]);
        pointer_frame(&mut app, &ctx, vec![egui::Event::PointerMoved(start + egui::vec2(100.0, 100.0))], 0.2);
        assert_eq!(app.ui.canvas.unsaved_stroke.as_ref(), Some(&retained));
        assert!(app.ui.canvas.gesture.is_none());
    }
}

#[test]
fn unrelated_button_release_does_not_finish_drawing_or_middle_pan() {
    for (held, other) in [(egui::PointerButton::Primary, egui::PointerButton::Middle), (egui::PointerButton::Middle, egui::PointerButton::Primary)] {
        let (mut app, ctx, rect) = pointer_fixture();
        let start = rect.center();
        pointer_frame(&mut app, &ctx, vec![pointer_button(start, held, true)], 0.1);
        pointer_frame(
            &mut app,
            &ctx,
            vec![pointer_button(start, other, true), pointer_button(start, other, false), egui::Event::PointerMoved(start + egui::vec2(20.0, 10.0))],
            0.2,
        );
        assert!(app.ui.canvas.gesture.is_some(), "{other:?} must not end {held:?}");
        pointer_frame(&mut app, &ctx, vec![pointer_button(start, held, false)], 0.3);
        assert!(app.ui.canvas.gesture.is_none());
        assert_eq!(app.ui.canvas.unsaved_stroke.is_some(), held == egui::PointerButton::Primary);
    }
}

#[test]
fn space_pan_uses_key_state_at_press_instead_of_end_of_frame() {
    let space = |pressed| egui::Event::Key { key: egui::Key::Space, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    let (mut app, ctx, rect) = pointer_fixture();
    pointer_frame(&mut app, &ctx, vec![space(true), pointer_button(rect.center(), egui::PointerButton::Primary, true), space(false)], 0.1);
    assert!(matches!(app.ui.canvas.gesture, Some(Gesture::Pan { button: egui::PointerButton::Primary, .. })));
    let (mut app, ctx, rect) = pointer_fixture();
    pointer_frame(&mut app, &ctx, vec![pointer_button(rect.center(), egui::PointerButton::Primary, true), space(true)], 0.1);
    assert!(matches!(app.ui.canvas.gesture, Some(Gesture::Draw(_))));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn coalesced_middle_pan_keeps_final_release_position_and_saves_camera() {
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let mut session = photocraft_engine::Session::new();
    session.enable_canvases(temp.path().join("canvas.sqlite3"), Default::default()).unwrap();
    session.flush_canvases(Duration::from_secs(15)).unwrap();
    session.execute("komaphone.canvas.create", json!({"name":"Pan fixture"})).unwrap();
    session.flush_canvases(Duration::from_secs(15)).unwrap();
    let mut app = PhotocraftApp::new(session, crate::Services::default());
    app.ui.canvas.open = true;
    let ctx = egui::Context::default();
    let rect = pointer_frame(&mut app, &ctx, Vec::new(), 0.0);
    let before = app.session.canvases.camera.clone().unwrap();
    let start = rect.center();
    let end = start + egui::vec2(140.0, 80.0);
    let mut events = vec![pointer_button(start, egui::PointerButton::Middle, true)];
    events.extend((1..=256).map(|step| egui::Event::PointerMoved(start + egui::vec2(step as f32 * 0.5, step as f32 * 0.25))));
    events.push(pointer_button(end, egui::PointerButton::Middle, false));
    pointer_frame(&mut app, &ctx, events, 0.1);
    assert_eq!(app.session.canvases.camera, Some(coordinates::pan(&before, [140.0, 80.0]).unwrap()));
    assert!(app.ui.canvas.gesture.is_none());
    assert!(app.ui.canvas.unsaved_stroke.is_none());
    assert!(app.ui.canvas.message.is_none());
    app.session.flush_canvases(Duration::from_secs(15)).unwrap();
    assert_eq!(app.session.canvases.active.as_ref().unwrap().stroke_count, 0);
    let camera = app.session.canvases.camera.clone().unwrap();
    app.session.execute("komaphone.canvas.open", json!({"canvas":camera.canvas})).unwrap();
    app.session.flush_canvases(Duration::from_secs(15)).unwrap();
    assert_eq!(app.session.canvases.camera, Some(camera));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn complete_coalesced_stroke_saves_every_ordered_sample_and_reopens_unchanged() {
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("canvas.sqlite3");
    let mut session = photocraft_engine::Session::new();
    session.enable_canvases(&path, Default::default()).unwrap();
    session.flush_canvases(Duration::from_secs(15)).unwrap();
    session.execute("komaphone.canvas.create", json!({"name":"Coalesced stroke fixture"})).unwrap();
    session.flush_canvases(Duration::from_secs(15)).unwrap();
    let mut app = PhotocraftApp::new(session, crate::Services::default());
    app.ui.canvas.open = true;
    let ctx = egui::Context::default();
    let rect = pointer_frame(&mut app, &ctx, Vec::new(), 0.0);
    let start = rect.center();
    let positions = [start, start + egui::vec2(10.0, -30.0), start + egui::vec2(25.0, 20.0), start + egui::vec2(45.0, -5.0)];
    // One actual egui frame, with a distinct mouse-up position and no
    // intervening paint/save calls between samples.
    pointer_frame(
        &mut app,
        &ctx,
        vec![
            pointer_button(positions[0], egui::PointerButton::Primary, true),
            egui::Event::PointerMoved(positions[1]),
            egui::Event::PointerMoved(positions[2]),
            pointer_button(positions[3], egui::PointerButton::Primary, false),
        ],
        0.1,
    );
    assert!(app.ui.canvas.gesture.is_none());
    assert!(app.ui.canvas.unsaved_stroke.is_none());
    assert!(app.ui.canvas.message.is_none());
    app.session.flush_canvases(Duration::from_secs(15)).unwrap();
    assert_eq!(app.session.canvases.active.as_ref().unwrap().stroke_count, 1);
    let saved = app.session.canvases.view.clone().unwrap();
    assert_eq!(saved.strokes.len(), 1);
    assert_eq!(saved.stats.full_strokes, 1);
    let stroke = &saved.strokes[0];
    let actual: Vec<_> = stroke
        .points
        .iter()
        .map(|point| {
            let world = coordinates::point(&stroke.anchor, *point).unwrap();
            let [x, y] = coordinates::point_to_screen(&saved.viewport, world).unwrap();
            rect.min + egui::vec2(x as f32, y as f32)
        })
        .collect();
    assert_eq!(actual.len(), positions.len());
    assert_eq!(stroke.anchor.depth, saved.viewport.camera.region.depth);
    // Authored coordinates are quantized to 1/1024 local units; conversion
    // back through f32 screen positions adds rounding at the viewport scale.
    let authored_pixel = saved.viewport.camera.zoom / scene::LOCAL_SUBPIXELS as f64;
    let screen_rounding = 4.0 * f64::from(f32::EPSILON) * f64::from(rect.max.x.abs().max(rect.max.y.abs()).max(1.0));
    let tolerance = authored_pixel + screen_rounding;
    for (index, (actual, expected)) in actual.iter().zip(positions).enumerate() {
        let error = f64::from((actual.x - expected.x).abs().max((actual.y - expected.y).abs()));
        assert!(error <= tolerance, "sample {index}: expected {expected:?}, actual {actual:?}, error {error}, bound {tolerance}");
    }
    let before = app.session.execute("komaphone.canvas.view", json!({})).unwrap();
    drop(app);

    let mut reopened = photocraft_engine::Session::new();
    reopened.enable_canvases(&path, Default::default()).unwrap();
    reopened.flush_canvases(Duration::from_secs(15)).unwrap();
    reopened.set_canvas_viewport(saved.viewport.width, saved.viewport.height);
    reopened.flush_canvases(Duration::from_secs(15)).unwrap();
    assert_eq!(reopened.canvases.view.as_ref().unwrap().strokes, saved.strokes);
    let after = reopened.execute("komaphone.canvas.view", json!({})).unwrap();
    assert_eq!(after["contentHash"], before["contentHash"]);
    assert_eq!(after["strokes"][0]["samples"], 4);
}

#[test]
fn canvas_text_fields_are_named_at_standard_and_high_dpi() {
    use egui_kittest::kittest::Queryable;
    for scale in [1.0, 2.0] {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        let camera = viewport().camera;
        app.ui.canvas.open = true;
        app.session.canvases.active = Some(scene::CanvasInfo {
            id: camera.canvas,
            owner: scene::OwnerId::new("22222222222222222222222222222222").unwrap(),
            name: "Accessible canvas".into(),
            created_at: String::new(),
            updated_at: String::new(),
            revision: 0,
            camera,
            bookmarks: Vec::new(),
            stroke_count: 0,
            undo_count: 0,
            redo_count: 0,
        });
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .with_pixels_per_point(scale)
            .with_max_steps(64)
            .build_ui_state(|ui, app| show(app, ui), app);
        // Harness::run retains the default accessibility audit. The original
        // unnamed fields failed that audit even though they rendered text.
        harness.run();
        for (label, value) in [("New canvas name", "My canvas"), ("Canvas name", "Accessible canvas"), ("Bookmark name", "A detail")] {
            assert_eq!(harness.get_by_role_and_label(egui::accesskit::Role::TextInput, label).value().as_deref(), Some(value), "scale {scale}: {label}");
        }
    }
}

#[test]
fn brush_keeps_screen_width_when_starting_at_new_scale() {
    let state = CanvasUi::default();
    let mut view = viewport();
    for _ in 0..7 {
        let draft = begin_draft(&state, &view, [512.0, 384.0]).unwrap();
        assert!((draft.width * view.camera.zoom - state.brush_width).abs() < 1e-10);
        view.camera = coordinates::zoom_at(&view, [512.0, 384.0], 100.0).unwrap();
    }
}

#[test]
fn a_stroke_crosses_internal_region_edges_in_one_gesture() {
    let view = viewport();
    let mut draft = begin_draft(&CanvasUi::default(), &view, [500.0, 384.0]).unwrap();
    append_draft(&mut draft, [530.0, 384.0]).unwrap();
    assert_eq!(draft.points.len(), 2);
    assert_eq!(draft.anchor.x.0, -1);
    assert!(draft.points.first().unwrap()[0] < 1024.0);
    assert!(draft.points.last().unwrap()[0] > 1024.0);
    assert_eq!(draft.viewport, view);
}

#[test]
fn locked_width_preserves_canvas_thickness_and_refuses_excess() {
    let state = CanvasUi { lock_width: true, locked_width: Some(WidthLock { depth: 0, local: 5.0 }), ..Default::default() };
    let mut view = viewport();
    view.camera = coordinates::zoom_at(&view, [512.0, 384.0], 100.0).unwrap();
    assert_eq!(begin_draft(&state, &view, [512.0, 384.0]).unwrap().width, 500.0);
    view.camera = coordinates::zoom_at(&view, [512.0, 384.0], 100.0).unwrap();
    assert!(begin_draft(&state, &view, [512.0, 384.0]).is_err());
}

#[test]
fn actual_egui_pointer_frames_keep_failed_stroke_and_do_not_edit_finite_document() {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.run("file.new", json!({"width":32,"height":32})).unwrap();
    let finite_revision = app.session.active().unwrap().revision;
    let view = viewport();
    app.ui.canvas.open = true;
    app.session.canvases.camera = Some(view.camera);
    let ctx = egui::Context::default();
    let paint = |app: &mut PhotocraftApp, events: Vec<egui::Event>, time: f64| {
        ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0))), events, time: Some(time), ..Default::default() },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| drawing_area(app, ui));
            },
        )
        .textures_delta
        .clear();
    };
    paint(&mut app, Vec::new(), 0.0);
    let rect = crate::komaphone_workspace::control_rect(&ctx, "canvas.drawing").unwrap();
    let start = rect.center();
    paint(
        &mut app,
        vec![
            egui::Event::PointerMoved(start),
            egui::Event::PointerButton { pos: start, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
        ],
        0.1,
    );
    assert!(matches!(&app.ui.canvas.gesture, Some(Gesture::Draw(draft)) if draft.points.len() == 1));
    let end = start + egui::vec2(100.0, 40.0);
    paint(&mut app, vec![egui::Event::PointerMoved(end)], 0.2);
    assert!(matches!(&app.ui.canvas.gesture, Some(Gesture::Draw(draft)) if draft.points.len() == 2));
    paint(&mut app, vec![egui::Event::PointerButton { pos: end, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }], 0.3);
    // This intentionally unconfigured store refuses persistence. The UI must retain
    // the complete unsaved gesture, rather than reporting or discarding a saved edit.
    assert!(app.ui.canvas.gesture.is_none());
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref().unwrap().points.len(), 2);
    assert!(app.ui.canvas.message.is_some());
    assert_eq!(app.session.active().unwrap().revision, finite_revision);
}

#[test]
fn projection_failure_is_visible_and_preserves_the_scene() {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    let view = viewport();
    app.ui.canvas.open = true;
    app.session.canvases.camera = Some(view.camera.clone());
    let stroke = Stroke {
        id: scene::StrokeId::new("22222222222222222222222222222222").unwrap(),
        canvas: view.camera.canvas,
        owner: scene::OwnerId::new("33333333333333333333333333333333").unwrap(),
        revision: 1,
        anchor: view.camera.region,
        points: vec![[0.0, 0.0]],
        width: -1.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    app.session.canvases.view = Some(scene::SceneView { viewport: view, revision: 1, strokes: vec![stroke.clone()], stats: Default::default() });
    let ctx = egui::Context::default();
    ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0))), ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| drawing_area(&mut app, ui));
    })
    .textures_delta
    .clear();
    let message = app.ui.canvas.message.as_deref().unwrap();
    assert!(message.contains("Cannot render") && message.contains("saved artwork remains unchanged"), "{message}");
    assert_eq!(app.session.canvases.view.as_ref().unwrap().strokes, vec![stroke]);
}

#[test]
fn frame_samples_are_bounded_finite_monotonic_and_not_persisted() {
    let mut state = CanvasUi::default();
    for frame in 0..300 {
        state.record_frame(frame, 12.5, frame as f64 * 0.016);
    }
    assert_eq!(state.frame_samples.len(), MAX_FRAME_SAMPLES);
    assert_eq!(state.frame_samples.front().unwrap().frame, 60);
    for invalid in [f64::NAN, f64::INFINITY, -1.0] {
        state.record_frame(300, invalid, 4.8);
    }
    for invalid in [f64::NAN, f64::INFINITY, -1.0, 4.7, 299.0 * 0.016, f64::MAX] {
        state.record_frame(300, 1.0, invalid);
    }
    state.record_frame(299, 1.0, 4.8);
    assert_eq!(state.frame_samples.back().unwrap().frame, 299);
    state.record_frame(300, 1.0, 4.8);
    let sample = state.frame_samples.back().unwrap();
    assert_eq!(sample.frame, 300);
    assert!((sample.interval_ms.unwrap() - 16.0).abs() < 1e-9);
    let restored: CanvasUi = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
    assert!(restored.frame_samples.is_empty());
    assert_eq!(restored.previous_frame_time, None);
}

#[test]
fn selection_change_resets_frame_interval_history() {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.ui.canvas.selected = Some(viewport().camera.canvas);
    app.ui.canvas.record_frame(1, 2.0, 1.0);
    assert_eq!(app.ui.canvas.frame_samples.back().unwrap().interval_ms, None);
    app.ui.canvas.record_frame(2, 2.0, 1.016);
    assert!(app.ui.canvas.frame_samples.back().unwrap().interval_ms.is_some());
    // Losing or switching the active canvas starts a fresh timing history.
    sync_active(&mut app);
    assert!(app.ui.canvas.frame_samples.is_empty());
    assert_eq!(app.ui.canvas.previous_frame_time, None);
    app.ui.canvas.record_frame(3, 2.0, 5.0);
    assert_eq!(app.ui.canvas.frame_samples.back().unwrap().interval_ms, None);
}

#[test]
fn switching_retains_unfinished_drawings_and_cancels_pan() {
    let view = viewport();
    let draft = begin_draft(&CanvasUi::default(), &view, [500.0, 300.0]).unwrap();
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.ui.canvas.selected = Some(view.camera.canvas);
    app.ui.canvas.gesture = Some(Gesture::Draw(draft.clone()));
    sync_active(&mut app);
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref(), Some(&draft));
    assert!(app.ui.canvas.gesture.is_none());
    assert!(app.ui.canvas.message.as_deref().unwrap().contains("unfinished stroke is retained"));
    app.ui.canvas.cancel_gesture_for_switch();
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref(), Some(&draft));
    app.ui.canvas.gesture = Some(Gesture::Pan { camera: view.camera.clone(), start: [0.0; 2], button: egui::PointerButton::Primary });
    app.ui.canvas.cancel_gesture_for_switch();
    assert!(app.ui.canvas.gesture.is_none());
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref(), Some(&draft));

    // Both drafts survive even if an inconsistent state bypassed the normal
    // rule that drawing cannot start while a rejected draft awaits recovery.
    let second = begin_draft(&CanvasUi::default(), &view, [700.0, 400.0]).unwrap();
    app.ui.canvas.gesture = Some(Gesture::Draw(second.clone()));
    app.ui.canvas.cancel_gesture_for_switch();
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref(), Some(&draft));
    assert_eq!(app.ui.canvas.gesture, Some(Gesture::Draw(second.clone())));
    app.ui.canvas.unsaved_stroke = None;
    app.ui.canvas.cancel_gesture_for_switch();
    assert_eq!(app.ui.canvas.unsaved_stroke.as_ref(), Some(&second));
    assert!(app.ui.canvas.gesture.is_none());
}

#[test]
fn preparing_close_keeps_refused_strokes_and_finishes_only_the_pointer_gesture() {
    let view = viewport();
    let first = begin_draft(&CanvasUi::default(), &view, [500.0, 300.0]).unwrap();
    let second = begin_draft(&CanvasUi::default(), &view, [700.0, 400.0]).unwrap();
    let mut state = CanvasUi { unsaved_stroke: Some(first.clone()), gesture: Some(Gesture::Draw(second.clone())), ..Default::default() };
    state.prepare_close();
    assert!(state.has_uncommitted_drawing());
    assert_eq!(state.unsaved_stroke.as_ref(), Some(&first));
    assert_eq!(state.gesture, Some(Gesture::Draw(second)));
    let before = state.drawing_snapshot();
    state.prepare_close();
    assert_eq!(state.drawing_snapshot(), before);
    state.gesture = Some(Gesture::Pan { camera: view.camera, start: [0.0; 2], button: egui::PointerButton::Primary });
    state.prepare_close();
    assert!(state.gesture.is_none());
    assert_eq!(state.unsaved_stroke.as_ref(), Some(&first));
}

#[test]
fn maximum_viewport_corner_selects_its_region_automatically() {
    let mut view = viewport();
    view.width = scene::MAX_VIEW_SIDE;
    view.height = scene::MAX_VIEW_SIDE;
    let center = coordinates::point(&view.camera.region, [1023.0, 1023.0]).unwrap();
    view.camera = coordinates::target(view.camera.canvas, center, 0, 0.5).unwrap();
    let draft = begin_draft(&CanvasUi::default(), &view, [8191.0, 8191.0]).unwrap();
    let point = draft.points.first().unwrap();
    assert!(point.iter().all(|coordinate| (0.0..1024.0).contains(coordinate)));
    assert_ne!(draft.anchor, view.camera.region);
}

#[test]
fn aggregate_projection_budget_rejects_before_painting_a_partial_stroke() {
    let view = viewport();
    let stroke = Stroke {
        id: scene::StrokeId::new("22222222222222222222222222222222").unwrap(),
        canvas: view.camera.canvas,
        owner: scene::OwnerId::new("33333333333333333333333333333333").unwrap(),
        revision: 1,
        anchor: view.camera.region,
        points: vec![[0.0, 0.0], [20.0, 10.0], [30.0, 40.0]],
        width: 5.0,
        color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        layer: 0,
        preserve_alpha: false,
    };
    let ctx = egui::Context::default();
    let mut counts = (1, scene::round::MAX_MESH_VERTICES - 1);
    let mut failure = None;
    ctx.run_ui(egui::RawInput::default(), |ui| {
        failure = paint_stroke(ui.painter(), Pos2::ZERO, &stroke, &view, &mut counts).err();
    })
    .textures_delta
    .clear();
    assert!(matches!(failure, Some(scene::Error::Limit(_))));
    assert_eq!(counts, (1, scene::round::MAX_MESH_VERTICES - 1));
}

#[test]
fn two_dense_saved_curves_share_the_view_without_exhausting_mesh_capacity() {
    let view = viewport();
    let strokes: Vec<_> = [-100.0, 100.0]
        .into_iter()
        .enumerate()
        .map(|(index, offset)| Stroke {
            id: scene::StrokeId::new(&format!("{:032x}", index + 1)).unwrap(),
            canvas: view.camera.canvas,
            owner: scene::OwnerId::new("33333333333333333333333333333333").unwrap(),
            revision: index as u64 + 1,
            anchor: view.camera.region,
            points: (0..scene::MAX_POINTS)
                .map(|sample| {
                    // Every tooth exceeds the display simplification error;
                    // this remains a mesh-capacity regression after smooth
                    // paths gain a bounded display-only simplification.
                    let x = -400.0 + sample as f64 / (scene::MAX_POINTS - 1) as f64 * 800.0;
                    let y = offset + if sample % 2 == 0 { -1.5 } else { 1.5 };
                    [x, y]
                })
                .collect(),
            width: 5.0,
            color: Srgba { rgba: [0.1, 0.2, 0.3, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        })
        .collect();
    let source_counts: Vec<_> = strokes.iter().map(|stroke| stroke.points.len()).collect();
    assert_eq!(source_counts, vec![scene::MAX_POINTS; 2]);
    let ctx = egui::Context::default();
    let mut counts = (0, 0);
    ctx.run_ui(egui::RawInput::default(), |ui| {
        for stroke in &strokes {
            paint_stroke(ui.painter(), Pos2::ZERO, stroke, &view, &mut counts).unwrap();
        }
    })
    .textures_delta
    .clear();
    assert_eq!(counts.0, 2);
    assert!(counts.1 > scene::MAX_VIEW_POINTS, "Regression must exceed the old mistaken source-point-as-mesh budget");
    assert!(counts.1 <= scene::round::MAX_MESH_VERTICES);
    assert_eq!(strokes.iter().map(|stroke| stroke.points.len()).collect::<Vec<_>>(), source_counts);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn release_at_sample_limit_preserves_warning_after_committing_prefix() {
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let mut session = photocraft_engine::Session::new();
    session.enable_canvases(temp.path().join("canvas.sqlite3"), Default::default()).unwrap();
    session.flush_canvases(Duration::from_secs(15)).unwrap();
    session.execute("komaphone.canvas.create", json!({"name":"Limit fixture"})).unwrap();
    session.flush_canvases(Duration::from_secs(15)).unwrap();
    let mut app = PhotocraftApp::new(session, crate::Services::default());
    app.ui.canvas.open = true;
    let ctx = egui::Context::default();
    let paint = |app: &mut PhotocraftApp, events: Vec<egui::Event>, time: f64| {
        ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0))), events, time: Some(time), ..Default::default() },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| drawing_area(app, ui));
            },
        )
        .textures_delta
        .clear();
    };
    paint(&mut app, Vec::new(), 0.0);
    let start = crate::komaphone_workspace::control_rect(&ctx, "canvas.drawing").unwrap().center();
    paint(
        &mut app,
        vec![
            egui::Event::PointerMoved(start),
            egui::Event::PointerButton { pos: start, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
        ],
        0.1,
    );
    let Some(Gesture::Draw(draft)) = &mut app.ui.canvas.gesture else { panic!("No native pointer gesture") };
    draft.points.resize(scene::MAX_POINTS, *draft.points.first().unwrap());
    let end = start + egui::vec2(10.0, 10.0);
    paint(
        &mut app,
        vec![
            egui::Event::PointerMoved(end),
            egui::Event::PointerButton { pos: end, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
        ],
        0.2,
    );
    assert!(app.ui.canvas.gesture.is_none());
    assert!(app.ui.canvas.unsaved_stroke.is_none(), "Valid prefix was accepted for storage");
    let warning = app.ui.canvas.message.as_deref().unwrap();
    assert!(warning.contains("sample limit") && warning.contains("start another stroke"), "{warning}");
    app.session.flush_canvases(Duration::from_secs(15)).unwrap();
    assert_eq!(app.session.canvases.active.as_ref().unwrap().stroke_count, 1);
    assert!(app.session.canvases.error.is_none());
}

#[test]
fn oversized_stroke_banner_branches_on_lock_width_in_local_canvas() {
    let canvas = CanvasId::new("11111111111111111111111111111111").unwrap();
    let mut camera = coordinates::home(canvas);
    camera.zoom = 0.5;
    let viewport = Viewport { camera, width: 800, height: 600 };

    // Unlocked (`lock_width == false`): brush_width=1500 at zoom=0.5 -> width=3000 > 2048.
    let unlocked_state = CanvasUi { brush_width: 1500.0, lock_width: false, ..CanvasUi::default() };
    let unlocked_err = input::begin_draft(&unlocked_state, &viewport, [400.0, 300.0]).unwrap_err();
    assert!(unlocked_err.contains("zoom in"), "unlocked banner must advise zooming in: {unlocked_err}");
    assert!(!unlocked_err.contains("Unlock thickness"), "unlocked banner must not say Unlock thickness: {unlocked_err}");
    assert!(!unlocked_err.contains("zoom out"), "unlocked banner must not advise zooming out: {unlocked_err}");

    // Locked (`lock_width == true`): keeps Unlock thickness advice.
    let locked_state = CanvasUi { brush_width: 1500.0, lock_width: true, ..CanvasUi::default() };
    let locked_err = input::begin_draft(&locked_state, &viewport, [400.0, 300.0]).unwrap_err();
    assert!(locked_err.contains("Unlock thickness"), "locked banner must retain Unlock thickness: {locked_err}");
}

#[test]
fn ew23_07_local_canvas_dismisses_open_popup_on_outside_press_without_drawing_or_wheel_zoom() {
    let (mut app, ctx, rect) = pointer_fixture();
    let popup_id = egui::Id::unique("ew23-07-local-canvas-popup");
    egui::Popup::open_id(&ctx, popup_id);
    assert!(egui::Popup::is_any_open(&ctx));

    let run_with_popup = |app: &mut PhotocraftApp, events: Vec<egui::Event>, time: f64, behavior: egui::PopupCloseBehavior| {
        ctx.run_ui(
            egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1024.0, 768.0))), events, time: Some(time), ..Default::default() },
            |ui| {
                // Mirror `komaphone_canvas::show`: snapshot popup state before chrome renders.
                app.ui.canvas.popup_open_at_frame_start = egui::Popup::is_any_open(ui.ctx());
                let anchor = Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(80.0, 24.0));
                egui::Popup::new(popup_id, ui.ctx().clone(), anchor.left_bottom(), ui.layer_id()).open_memory(None).close_behavior(behavior).show(|ui| {
                    ui.label("Popup item");
                });
                egui::CentralPanel::default().show(ui, |ui| drawing_area(app, ui));
            },
        )
        .textures_delta
        .clear();
    };

    run_with_popup(&mut app, vec![], 0.05, egui::PopupCloseBehavior::CloseOnClick);
    assert!(egui::Popup::is_any_open(&ctx));

    let start = rect.center();
    let zoom_before = app.session.canvases.camera.as_ref().unwrap().zoom;
    run_with_popup(
        &mut app,
        vec![
            egui::Event::PointerMoved(start),
            egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 3.0),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            },
        ],
        0.10,
        egui::PopupCloseBehavior::CloseOnClick,
    );
    assert_eq!(app.session.canvases.camera.as_ref().unwrap().zoom, zoom_before, "wheel zoom must not fire while popup is open");

    let drag_end = start + egui::vec2(40.0, 20.0);
    run_with_popup(
        &mut app,
        vec![egui::Event::PointerMoved(start), pointer_button(start, egui::PointerButton::Primary, true)],
        0.15,
        egui::PopupCloseBehavior::CloseOnClick,
    );
    assert!(!egui::Popup::is_any_open(&ctx), "outside press on local canvas must close CloseOnClick popup");
    assert!(app.ui.canvas.gesture.is_none(), "dismissing press must not start a stroke");
    run_with_popup(&mut app, vec![egui::Event::PointerMoved(drag_end)], 0.18, egui::PopupCloseBehavior::CloseOnClick);
    run_with_popup(
        &mut app,
        vec![egui::Event::PointerMoved(drag_end), pointer_button(drag_end, egui::PointerButton::Primary, false)],
        0.20,
        egui::PopupCloseBehavior::CloseOnClick,
    );
    assert!(app.ui.canvas.gesture.is_none() && app.ui.canvas.unsaved_stroke.is_none(), "dismissing drag must not paint");
    assert!(app.ui.canvas.dismiss_pointer.is_none());

    // Also verify CloseOnClickOutside (where egui closes the popup before drawing_area runs) does not start a stroke.
    egui::Popup::open_id(&ctx, popup_id);
    run_with_popup(&mut app, vec![], 0.25, egui::PopupCloseBehavior::CloseOnClickOutside);
    assert!(egui::Popup::is_any_open(&ctx));
    run_with_popup(
        &mut app,
        vec![egui::Event::PointerMoved(start), pointer_button(start, egui::PointerButton::Primary, true)],
        0.30,
        egui::PopupCloseBehavior::CloseOnClickOutside,
    );
    assert!(!egui::Popup::is_any_open(&ctx));
    assert!(app.ui.canvas.gesture.is_none(), "CloseOnClickOutside dismissing press must not start a stroke");
    run_with_popup(
        &mut app,
        vec![egui::Event::PointerMoved(drag_end), pointer_button(drag_end, egui::PointerButton::Primary, false)],
        0.35,
        egui::PopupCloseBehavior::CloseOnClickOutside,
    );
    assert!(app.ui.canvas.gesture.is_none() && app.ui.canvas.unsaved_stroke.is_none());
    assert!(app.ui.canvas.dismiss_pointer.is_none());
}
