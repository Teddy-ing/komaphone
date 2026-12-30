use super::*;
use crate::komaphone_world::{CanvasId, Sense, TourStop, WorldUi, can_retry_unfinished};
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use scene::{
    OwnerId,
    shared::{DeviceId, WorldState},
    world_protocol::CanvasSummary,
};
use std::sync::Arc;

fn fixture() -> (PhotocraftApp, egui::Context, Viewport) {
    let canvas = CanvasId::new("11111111111111111111111111111111").unwrap();
    let owner = OwnerId::new("22222222222222222222222222222222").unwrap();
    let world = Arc::new(WorldState::new(canvas, owner, "Input fixture".into()).unwrap());
    let camera = coordinates::home(canvas);
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.session.worlds.account =
        Some(Account { endpoint: "http://127.0.0.1:41234".into(), profile: owner, device: DeviceId::new("33333333333333333333333333333333").unwrap() });
    app.session.worlds.active = Some(Canvas {
        info: CanvasSummary {
            canvas,
            owner,
            name: world.name.clone(),
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
            import_origin: None,
        },
        canonical: world.clone(),
        display: world,
        pending: 0,
        viewer: Viewer { camera: camera.clone(), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    });
    (app, egui::Context::default(), Viewport { camera, width: 800, height: 600 })
}
fn frame(app: &mut PhotocraftApp, ctx: &egui::Context, view: &Viewport, time: f64, events: Vec<egui::Event>) -> Rect {
    let mut rect = Rect::NOTHING;
    ctx.run_ui(
        egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))), time: Some(time), events, ..Default::default() },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (area, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
                rect = area;
                pointer(app, ui, area, &response, view);
            });
        },
    )
    .textures_delta
    .clear();
    rect
}
fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
}

#[test]
fn world_pointer_keeps_all_measured_points_and_release_when_save_is_refused() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let a = rect.min + egui::vec2(40.0, 40.0);
    let b = a + egui::vec2(20.0, 30.0);
    let c = a + egui::vec2(50.0, -10.0);
    let d = a + egui::vec2(80.0, 15.0);
    frame(
        &mut app,
        &ctx,
        &view,
        0.1,
        vec![egui::Event::PointerMoved(a), button(a, true), egui::Event::PointerMoved(b), egui::Event::PointerMoved(c), button(d, false)],
    );
    let draft = app.ui.world.draft.as_ref().unwrap();
    assert!(!draft.drawing && !draft.submitted);
    assert_eq!(draft.stroke.points.len(), 4);
    for (actual, position) in draft.stroke.points.iter().zip([a, b, c, d]) {
        let expected = coordinates::screen_to_point(&view, [f64::from(position.x - rect.left()), f64::from(position.y - rect.top())])
            .and_then(|point| coordinates::local_at(&draft.stroke.anchor, point))
            .unwrap();
        assert_eq!(*actual, expected);
    }
    assert!(app.ui.world.message.is_some());
    assert!(app.ui.world.unfinished());
}
#[test]
fn world_pointer_account_switch_retains_original_prefix_and_never_finishes_as_new_owner() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let a = rect.center();
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(a), button(a, true)]);
    let before = app.ui.world.draft.as_ref().unwrap().clone();
    app.session.worlds.account.as_mut().unwrap().profile = OwnerId::new("44444444444444444444444444444444").unwrap();
    frame(&mut app, &ctx, &view, 0.2, vec![egui::Event::PointerMoved(a + egui::vec2(50.0, 0.0)), button(a + egui::vec2(60.0, 0.0), false)]);
    let after = app.ui.world.draft.as_ref().unwrap();
    assert_eq!(after.stroke.points, before.stroke.points);
    assert_eq!(after.account, before.account);
    assert!(!after.drawing && !after.submitted);
    assert!(!can_retry_unfinished(&app));
}
#[test]
fn world_pointer_focus_loss_retains_unsaved_prefix_and_blocks_new_stroke() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let a = rect.center();
    frame(
        &mut app,
        &ctx,
        &view,
        0.1,
        vec![egui::Event::PointerMoved(a), button(a, true), egui::Event::PointerMoved(a + egui::vec2(25.0, 25.0)), egui::Event::WindowFocused(false)],
    );
    let before = app.ui.world.draft.as_ref().unwrap().clone();
    assert_eq!(before.stroke.points.len(), 2);
    assert!(!before.drawing);
    frame(&mut app, &ctx, &view, 0.2, vec![button(a + egui::vec2(50.0, 50.0), true)]);
    assert_eq!(app.ui.world.draft.as_ref().unwrap(), &before);
}

#[test]
fn world_scope_switch_clears_private_fields_but_preserves_unfinished_art() {
    let (mut app, ctx, view) = fixture();
    super::super::prune(&mut app, &ctx);
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let point = rect.center();
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(point), button(point, true)]);
    let draft = app.ui.world.draft.as_ref().unwrap().clone();
    app.ui.world.tour_name = "Private tour title".into();
    app.ui.world.rename = "Private canvas title".into();
    app.ui.world.export_path = "private/path.png".into();
    app.ui.world.bookmark = "Private destination".into();
    app.ui.world.tour_stops.push(TourStop { camera: view.camera.clone(), travel_ms: 0, pause_ms: 1000, target: None });
    let serialized = serde_json::to_string(&app.ui.world).unwrap();
    for private in ["Private", "private/path", view.camera.canvas.as_str()] {
        assert!(!serialized.contains(private), "unscoped preferences retained {private}");
    }
    let restored: WorldUi = serde_json::from_str(&serialized).unwrap();
    assert!(restored.tour_stops.is_empty() && restored.export_path.is_empty());
    app.session.worlds.account.as_mut().unwrap().profile = OwnerId::new("44444444444444444444444444444444").unwrap();
    super::super::prune(&mut app, &ctx);
    assert_eq!(app.ui.world.tour_name, WorldUi::default().tour_name);
    assert!(app.ui.world.rename.is_empty() && app.ui.world.export_path.is_empty() && app.ui.world.tour_stops.is_empty());
    assert_eq!(app.ui.world.bookmark, WorldUi::default().bookmark);
    let retained = app.ui.world.draft.as_ref().unwrap();
    assert_eq!(retained.account, draft.account);
    assert_eq!(retained.stroke.points, draft.stroke.points);
    assert!(!retained.drawing && !retained.submitted);
    assert!(app.ui.world.message.as_ref().unwrap().contains("unfinished stroke"));
}

#[test]
fn same_stroke_identity_on_another_canvas_never_consumes_the_retained_original_draft() {
    fn sync_frame(app: &mut PhotocraftApp, ctx: &egui::Context, time: f64) {
        ctx.run_ui(egui::RawInput { time: Some(time), ..Default::default() }, |ui| super::super::sync(app, ui)).textures_delta.clear();
    }
    fn accepted_canvas(canvas: CanvasId, draft: &Draft) -> Canvas {
        use scene::shared::{AcceptedOp, Edit, OpId, WorldOp};
        let mut world = WorldState::new(canvas, draft.account.profile, "Accepted artwork".into()).unwrap();
        world
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new("55555555555555555555555555555555").unwrap(),
                    canvas,
                    author: draft.account.profile,
                    device: draft.account.device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: Edit::AddStroke {
                        stroke: scene::Stroke {
                            id: draft.id,
                            canvas,
                            owner: draft.account.profile,
                            revision: 0,
                            anchor: draft.stroke.anchor,
                            points: draft.stroke.points.clone(),
                            width: draft.stroke.width,
                            color: draft.stroke.color,
                            erase: draft.stroke.erase,
                            brush: draft.brush.clone(),
                            samples: None,
                            layer: 0,
                            preserve_alpha: false,
                        },
                    },
                },
            })
            .unwrap();
        // Exercise a real accepted/reopened scene, not a manually inserted ID.
        // The same stroke ID is valid independently in both canvas namespaces.
        let world: WorldState = serde_json::from_slice(&serde_json::to_vec(&world).unwrap()).unwrap();
        world.validate().unwrap();
        let world = Arc::new(world);
        Canvas {
            info: CanvasSummary {
                canvas,
                owner: draft.account.profile,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: Viewer { camera: coordinates::home(canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            notice: None,
        }
    }

    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let first = rect.center();
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(first), button(first, true), button(first + egui::vec2(30.0, 20.0), false)]);
    let original = app.ui.world.draft.as_ref().unwrap().clone();
    assert!(!original.drawing && !original.submitted);
    assert_eq!(original.stroke.points.len(), 2);
    let a = original.stroke.viewport.camera.canvas;
    let b = CanvasId::new("44444444444444444444444444444444").unwrap();
    assert_eq!(app.session.worlds.account.as_ref(), Some(&original.account));

    app.session.worlds.durable_strokes.insert((b, original.id));
    sync_frame(&mut app, &ctx, 0.2);
    assert_eq!(app.ui.world.draft.as_ref(), Some(&original), "Canvas B's durable receipt must retain every field of canvas A's original draft");
    app.session.worlds.durable_strokes.insert((a, original.id));
    sync_frame(&mut app, &ctx, 0.3);
    assert!(app.ui.world.draft.is_none(), "The matching canvas A receipt completes the retained draft");

    app.session.worlds.durable_strokes.clear();
    app.ui.world.draft = Some(original.clone());
    app.session.worlds.active = Some(accepted_canvas(b, &original));
    sync_frame(&mut app, &ctx, 0.4);
    assert_eq!(app.ui.world.draft.as_ref(), Some(&original), "Canvas B's accepted display must not consume canvas A's draft with the same ID");
    // A mismatched summary cannot lend its canvas identity to a foreign display.
    app.session.worlds.active.as_mut().unwrap().info.canvas = a;
    sync_frame(&mut app, &ctx, 0.5);
    assert_eq!(app.ui.world.draft.as_ref(), Some(&original));
    app.session.worlds.active = Some(accepted_canvas(a, &original));
    sync_frame(&mut app, &ctx, 0.6);
    assert!(app.ui.world.draft.is_none(), "Only canvas A's matching accepted display completes the retained draft");
}

#[test]
fn world_brush_draft_captures_opacity_preset_pencil_and_eraser_from_session_brush() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let pos = rect.center();

    // 1. Brush with 40% opacity, 35% flow, 25% hardness, red foreground.
    app.run("tools.setColors", json!({"foreground": [0.9, 0.1, 0.2, 1.0]})).unwrap();
    app.run("tools.setBrush", json!({"brush": {"size": 30.0, "opacity": 0.4, "flow": 0.35, "hardness": 0.25}})).unwrap();
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    let draft = app.ui.world.draft.as_ref().unwrap();
    let brush = draft.brush.as_deref().expect("world brush draft must attach StrokeBrush");
    assert!((brush.opacity - 0.4).abs() < 1e-5);
    assert!((brush.flow - 0.35).abs() < 1e-5);
    assert!((brush.hardness - 0.25).abs() < 1e-5);
    assert!(!draft.stroke.erase);
    assert!((draft.stroke.color.rgba[3] - 0.4).abs() < 1e-5);
    assert!(draft.preview_brush.is_some());
    assert_eq!(draft.samples.len(), draft.stroke.points.len());
    app.ui.world.draft = None;

    // 2. Pencil tool forces aliased hard tip with 100% flow.
    super::super::select_world_tool(&mut app, crate::Tool::Pencil);
    app.run("tools.setBrush", json!({"brush": {"size": 10.0, "opacity": 0.5, "flow": 0.2, "hardness": 0.0}})).unwrap();
    frame(&mut app, &ctx, &view, 0.2, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    let draft = app.ui.world.draft.as_ref().unwrap();
    let brush = draft.brush.as_deref().unwrap();
    assert!(brush.aliased);
    assert_eq!(brush.hardness, 1.0);
    assert_eq!(brush.flow, 1.0);
    assert!((brush.opacity - 0.5).abs() < 1e-5);
    assert!(!draft.stroke.erase);
    app.ui.world.draft = None;

    // 3. Eraser tool preserves partial opacity & softness while forcing erase=true, behind=false, Normal mode.
    super::super::select_world_tool(&mut app, crate::Tool::Eraser);
    app.run("tools.setBrush", json!({"brush": {"size": 24.0, "opacity": 0.6, "hardness": 0.1, "behind": true}})).unwrap();
    frame(&mut app, &ctx, &view, 0.3, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    let draft = app.ui.world.draft.as_ref().unwrap();
    let brush = draft.brush.as_deref().unwrap();
    assert!(draft.stroke.erase);
    assert!(!brush.behind);
    assert!((brush.opacity - 0.6).abs() < 1e-5);
    assert!((brush.hardness - 0.1).abs() < 1e-5);
}

#[test]
fn world_airbrush_stationary_hold_appends_timed_samples_and_right_click_opens_brush_picker() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let pos = rect.center();

    // Right-click opens Quick Wheel at the pointer (instead of Brush Preset picker).
    assert!(app.ui.brush_picker.is_none());
    assert!(!app.ui.komaphone.quick_wheel.open);
    frame(
        &mut app,
        &ctx,
        &view,
        0.05,
        vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Secondary, pressed: true, modifiers: egui::Modifiers::NONE }],
    );
    assert!(app.ui.komaphone.quick_wheel.open);
    assert!(app.ui.brush_picker.is_none());
    crate::komaphone_quick_wheel::close(&mut app, &ctx);
    assert!(!app.ui.komaphone.quick_wheel.open);

    // Select Airbrush Soft preset and hold stationary across multiple frames.
    app.run("tools.setBrush", json!({"preset": "Airbrush Soft"})).unwrap();
    frame(&mut app, &ctx, &view, 0.10, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    assert_eq!(app.ui.world.draft.as_ref().unwrap().stroke.points.len(), 1);
    assert_eq!(app.ui.world.draft.as_ref().unwrap().samples.len(), 1);

    // Holding still for 50ms then 100ms advances timed stationary samples for airbrush build-up.
    frame(&mut app, &ctx, &view, 0.15, vec![]);
    frame(&mut app, &ctx, &view, 0.20, vec![]);
    let draft = app.ui.world.draft.as_ref().unwrap();
    assert!(draft.stroke.points.len() >= 3, "stationary airbrush hold must emit advancing points");
    assert_eq!(draft.samples.len(), draft.stroke.points.len());
    assert!(draft.samples.last().unwrap().time_ms >= 90.0);
    assert!(draft.samples.windows(2).all(|w| w[1].time_ms >= w[0].time_ms));
}

#[test]
fn active_drag_and_in_flight_submit_keep_chrome_visually_enabled_while_stranded_draft_disables_it() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let pos = rect.center();
    assert!(!app.ui.world.unfinished());
    assert!(!app.ui.world.has_stranded_draft());

    // 1. Active mouse drag: `unfinished()` blocks actions/close, `has_stranded_draft()` stays false so chrome never flashes grey.
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    assert!(app.ui.world.unfinished());
    assert!(app.ui.world.draft.as_ref().unwrap().drawing);
    assert!(!app.ui.world.has_stranded_draft());

    // 2. Submitted draft awaiting brief SQLite commit: still not stranded (no toolbar button flash).
    if let Some(draft) = app.ui.world.draft.as_mut() {
        draft.drawing = false;
        draft.submitted = true;
    }
    assert!(app.ui.world.unfinished());
    assert!(!app.ui.world.has_stranded_draft());

    // 3. Stranded/interrupted draft (neither drawing nor submitted): visually disables chrome and exposes Retry.
    if let Some(draft) = app.ui.world.draft.as_mut() {
        draft.drawing = false;
        draft.submitted = false;
    }
    assert!(app.ui.world.unfinished());
    assert!(app.ui.world.has_stranded_draft());
}

#[test]
fn oversized_stroke_banner_branches_on_lock_width_in_shared_canvas() {
    let (mut app, _ctx, mut view) = fixture();
    view.camera.zoom = 0.5;
    app.session.tools.brush.size = 1500.0;
    let account = app.session.worlds.account.clone().unwrap();

    // Unlocked (`lock_width = false`): must advise reducing brush size or zooming in, never Unlock thickness / zoom out.
    app.ui.world.tools.lock_width = false;
    let unlocked = begin_world_draft(&mut app, account.clone(), &view, [400.0, 300.0], 0.0, Default::default(), false).unwrap_err();
    assert!(unlocked.contains("zoom in"), "unlocked banner must advise zooming in: {unlocked}");
    assert!(!unlocked.contains("Unlock thickness"), "unlocked banner must not mention Unlock thickness: {unlocked}");
    assert!(!unlocked.contains("zoom out"), "unlocked banner must not mention zoom out: {unlocked}");

    // Locked (`lock_width = true`): keeps Unlock thickness advice.
    app.ui.world.tools.lock_width = true;
    let locked = begin_world_draft(&mut app, account, &view, [400.0, 300.0], 0.0, Default::default(), false).unwrap_err();
    assert!(locked.contains("Unlock thickness"), "locked banner must retain Unlock thickness: {locked}");
}

#[test]
fn returning_from_advanced_switches_unsupported_blur_tool_back_to_brush() {
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.ui.komaphone.enabled = false;
    app.ui.tool = crate::Tool::Blur;
    assert!(!crate::komaphone_workspace::TOOLS.iter().any(|(t, _)| *t == app.ui.tool));

    assert!(crate::komaphone_workspace::open_workroom(&mut app));
    assert!(app.ui.komaphone.enabled);
    assert_eq!(app.ui.tool, crate::Tool::Brush, "unsupported Blur tool must switch back to Brush in Workroom");

    // Returning via `advanced_return` banner also resets unsupported tools.
    app.ui.komaphone.enabled = false;
    app.ui.tool = crate::Tool::Blur;
    let ctx = egui::Context::default();
    let mut click_pos = egui::Pos2::ZERO;
    ctx.run_ui(egui::RawInput::default(), |ui| {
        crate::komaphone_workspace::advanced_return(&mut app, ui);
        if let Some(r) = crate::komaphone_workspace::control_rect(ui.ctx(), "workspace.drawing") {
            click_pos = r.center();
        }
    })
    .textures_delta
    .clear();
    for pressed in [true, false] {
        ctx.run_ui(
            egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton { pos: click_pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
                ],
                ..Default::default()
            },
            |ui| crate::komaphone_workspace::advanced_return(&mut app, ui),
        )
        .textures_delta
        .clear();
    }
    assert!(app.ui.komaphone.enabled);
    assert_eq!(app.ui.tool, crate::Tool::Brush);
}

#[test]
fn canvas_pointer_press_surrenders_size_dragvalue_focus_so_shortcuts_dispatch() {
    let (mut app, ctx, view) = fixture();
    app.ui.world.tool = WorldTool::Eraser;
    let mut size_val = 24.0_f32;

    let run_pass = |app: &mut PhotocraftApp, size_val: &mut f32, events: Vec<egui::Event>, focus_drag: bool| -> (Rect, Rect, bool) {
        let mut d_rect = Rect::NOTHING;
        let mut c_rect = Rect::NOTHING;
        ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))), events, ..Default::default() }, |ui| {
            egui::Panel::top("size-bar").show(ui, |ui| {
                let resp = ui.add(egui::DragValue::new(size_val).range(1.0..=2000.0));
                d_rect = resp.rect;
                if focus_drag {
                    resp.request_focus();
                }
            });
            egui::CentralPanel::default().show(ui, |ui| {
                let (area, response) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
                c_rect = area;
                pointer(app, ui, area, &response, &view);
            });
        })
        .textures_delta
        .clear();
        super::super::shortcuts(app, &ctx);
        (d_rect, c_rect, ctx.egui_wants_keyboard_input())
    };

    // 1. Focus the numeric Size DragValue -> egui wants keyboard input and `B` shortcut is blocked.
    let (drag_rect, canvas_rect, wants_kb) = run_pass(&mut app, &mut size_val, vec![], true);
    assert!(drag_rect.is_positive() && canvas_rect.is_positive());
    assert!(wants_kb, "focused Size DragValue should initially hold keyboard focus");

    // 2. Press on the Shared Canvas rect (Middle pan click so no unfinished draft remains): focus must be surrendered!
    let mid = canvas_rect.center();
    let (_, _, wants_kb_after_press) = run_pass(
        &mut app,
        &mut size_val,
        vec![
            egui::Event::PointerMoved(mid),
            egui::Event::PointerButton { pos: mid, button: egui::PointerButton::Middle, pressed: true, modifiers: egui::Modifiers::NONE },
            egui::Event::PointerButton { pos: mid, button: egui::PointerButton::Middle, pressed: false, modifiers: egui::Modifiers::NONE },
        ],
        false,
    );
    assert!(!wants_kb_after_press, "Shared Canvas pointer press must surrender DragValue keyboard focus");

    // 3. Pressing `B` must now dispatch `shortcuts()` and switch back to Brush!
    let _ = run_pass(
        &mut app,
        &mut size_val,
        vec![egui::Event::Key { key: egui::Key::B, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE }],
        false,
    );
    assert_eq!(app.ui.world.tool, WorldTool::Brush, "B shortcut must dispatch after canvas press surrenders focus");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn preparing_overlay_paints_contrasting_card_backdrop_pill() {
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::default());
    let tokens = crate::theme::Tokens::get(&ctx);
    let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(640.0, 480.0));
    let mut backing = Rect::NOTHING;
    let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(rect), ..Default::default() }, |ui| {
        let painter = ui.painter_at(rect);
        backing = super::super::render::paint_status_overlay_pill(&painter, rect, &tokens, "Preparing the selected canvas revision…");
    });
    out.textures_delta.clear();
    assert!(backing.width() > 100.0 && backing.height() > 16.0, "pill rect must wrap overlay galley: {backing:?}");
    let has_card_fill = out.shapes.iter().any(|s| {
        matches!(
            &s.shape,
            egui::Shape::Rect(r) if r.rect == backing && r.fill == tokens.card
        )
    });
    let has_text = out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.job.text.contains("Preparing")));
    assert!(has_card_fill, "overlay must paint a contrasting tokens.card backdrop pill");
    assert!(has_text, "overlay must paint the message galley inside the pill");
}

#[test]
fn window_title_prefers_shared_canvas_name_over_background_workroom_document() {
    let (mut app, _, _) = fixture();
    app.ui.komaphone.enabled = true;
    app.run("file.new", json!({"name": "Background Workroom Draft", "width": 128, "height": 128})).unwrap();
    assert_eq!(crate::panels::title_bar::window_title(&app), "Background Workroom Draft — Komaphone");

    // Opening Shared Canvases must show the active shared canvas name rather than the background Workroom doc.
    app.ui.world.open = true;
    app.session.worlds.active.as_mut().unwrap().info.name = "Team Mural".into();
    assert_eq!(crate::panels::title_bar::window_title(&app), "Team Mural — Komaphone");

    // Switching to Canvases or Gallery must likewise reflect the active mode.
    app.ui.world.open = false;
    app.ui.canvas.open = true;
    let solo_canvas = CanvasId::new("11111111111111111111111111111111").unwrap();
    app.session.canvases.active = Some(scene::CanvasInfo {
        id: solo_canvas,
        owner: OwnerId::new("22222222222222222222222222222222").unwrap(),
        name: "Solo Endless".into(),
        created_at: String::new(),
        updated_at: String::new(),
        revision: 0,
        camera: coordinates::home(solo_canvas),
        bookmarks: Vec::new(),
        stroke_count: 0,
        undo_count: 0,
        redo_count: 0,
    });
    assert_eq!(crate::panels::title_bar::window_title(&app), "Solo Endless — Komaphone");

    app.ui.canvas.open = false;
    app.ui.gallery.open = true;
    assert_eq!(crate::panels::title_bar::window_title(&app), "Gallery — Komaphone");
}

#[test]
fn hiding_active_layer_keeps_all_eight_layer_row_y_positions_unchanged() {
    let (mut app, ctx, _) = fixture();
    PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::default());

    let measure_rows = |app: &mut PhotocraftApp| -> Vec<f32> {
        ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 600.0))), ..Default::default() }, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                super::super::layers_panel::show(app, ui, true);
            });
        })
        .textures_delta
        .clear();
        (0..scene::shared::LAYER_COUNT)
            .map(|id| crate::komaphone_workspace::control_rect(&ctx, &format!("world.layer.{id}.select")).expect("layer row rect").top())
            .collect()
    };

    let tops_visible = measure_rows(&mut app);
    app.session.worlds.active.as_mut().unwrap().viewer.hidden_layers = 1u8 << 0;
    let tops_hidden = measure_rows(&mut app);
    assert_eq!(tops_visible.len(), scene::shared::LAYER_COUNT);
    assert_eq!(tops_visible, tops_hidden, "toggling active layer visibility must not shift any of the 8 layer rows vertically");
}

#[test]
fn member_locate_excludes_local_device_and_member_names_left_align() {
    use photocraft_engine::scene::world_protocol::{Member, Peer, Person};

    let (mut app, ctx, view) = fixture();
    PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::default());
    let local_account = app.session.worlds.account.clone().unwrap();
    let peer_profile = OwnerId::new("55555555555555555555555555555555").unwrap();
    let peer_device = DeviceId::new("66666666666666666666666666666666").unwrap();

    app.session.worlds.people =
        vec![Person { profile: local_account.profile, display_name: "Me".into() }, Person { profile: peer_profile, display_name: "Al".into() }];
    app.session.worlds.members = vec![Member { profile: local_account.profile, owner: true }, Member { profile: peer_profile, owner: false }];
    app.session.worlds.peers = vec![
        // Own active device presence echo: MUST be excluded from [Locate]!
        Peer {
            profile: local_account.profile,
            device: local_account.device,
            camera: view.camera.clone(),
            preview: Vec::new(),
            cursor: None,
            stroke: None,
            expires_at_ms: 1000,
            active_layer: 0,
        },
        // Remote collaborator presence: MUST match [Locate]!
        Peer {
            profile: peer_profile,
            device: peer_device,
            camera: view.camera.clone(),
            preview: Vec::new(),
            cursor: None,
            stroke: None,
            expires_at_ms: 1000,
            active_layer: 0,
        },
    ];

    assert!(
        super::super::panels::member_locate_camera(&app, local_account.profile).is_none(),
        "own active device must be excluded from member [Locate] lookup"
    );
    assert!(super::super::panels::member_locate_camera(&app, peer_profile).is_some(), "remote device must match member [Locate] lookup");

    // Another device signed into the same profile DOES match [Locate].
    let second_own_device = DeviceId::new("77777777777777777777777777777777").unwrap();
    app.session.worlds.peers.push(Peer {
        profile: local_account.profile,
        device: second_own_device,
        camera: view.camera.clone(),
        preview: Vec::new(),
        cursor: None,
        stroke: None,
        expires_at_ms: 1000,
        active_layer: 0,
    });
    assert!(super::super::panels::member_locate_camera(&app, local_account.profile).is_some());

    // Render People panel and verify short member names left-align flush with the owner row.
    ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 600.0))), ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            super::super::panels::members_for_test(&mut app, ui, true, true);
        });
    })
    .textures_delta
    .clear();
    let owner_left = crate::komaphone_workspace::control_rect(&ctx, &format!("world.member.name.{}", local_account.profile.as_str())).unwrap().left();
    let member_left = crate::komaphone_workspace::control_rect(&ctx, &format!("world.member.name.{}", peer_profile.as_str())).unwrap().left();
    assert!((owner_left - member_left).abs() < 1.0, "member names must left-align flush: owner={owner_left} vs member={member_left}");
}

#[test]
fn builtin_blender_presets_remain_in_paint_crate_for_advanced_workspace() {
    use photocraft_paint::{SmudgeMode, presets};

    let builtin = presets::builtin();
    let expected = [
        ("Blender Blur", SmudgeMode::Blur),
        ("Blender Basic", SmudgeMode::Dulling),
        ("Blender Knife Edge", SmudgeMode::Smearing),
        ("Blender Textured Soft", SmudgeMode::Smearing),
        ("Blender Rake", SmudgeMode::Smearing),
    ];
    for (preset_name, expected_mode) in expected {
        let preset = presets::find(&builtin, preset_name).expect("built-in blender preset must remain for Advanced workspace");
        assert_eq!(preset.group, "Blenders");
        assert_eq!(preset.brush.smudge.as_ref().expect("smudge settings").mode, expected_mode);
        assert!(crate::komaphone_workspace::is_blender_preset(preset));
    }
}

#[test]
fn spp01_saved_stroke_retains_visual_draft_until_renderer_absorbs_and_clears_on_switch() {
    fn sync_frame(app: &mut PhotocraftApp, ctx: &egui::Context, time: f64) {
        ctx.run_ui(egui::RawInput { time: Some(time), ..Default::default() }, |ui| super::super::sync(app, ui)).textures_delta.clear();
    }
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let p0 = rect.center();
    let p1 = p0 + egui::vec2(24.0, 0.0);

    // Draw and submit a stroke.
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(p0), button(p0, true)]);
    frame(&mut app, &ctx, &view, 0.12, vec![egui::Event::PointerMoved(p1), button(p1, false)]);
    let draft_id = app.ui.world.draft.as_ref().expect("draft held pending durable commit").id;
    let canvas_id = app.session.worlds.active.as_ref().unwrap().info.canvas;

    // Simulate Event::Saved arriving before Event::State / WorldRenderer rebuild.
    app.session.worlds.durable_strokes.insert((canvas_id, draft_id));
    sync_frame(&mut app, &ctx, 0.14);
    assert!(app.ui.world.draft.is_none(), "input draft must release immediately so rapid strokes stay unblocked");
    assert!(!app.ui.world.unfinished(), "unfinished() must clear immediately on Event::Saved");
    assert_eq!(app.ui.world.retained_visual_drafts.len(), 1, "visual draft must stay retained until tile/renderer absorption");

    let (previews, local_live) = super::super::render::collect_previews(&app, &view, false, None);
    assert!(previews.iter().any(|p| p.stroke.id == draft_id), "retained draft must keep rendering in previews");
    assert!(local_live.iter().any(|spec| spec.id == draft_id), "retained brush draft must keep LiveTileBrush continuity");

    // Draw a rapid consecutive 2nd stroke immediately before Event::State absorption — input stays unblocked
    // and both drafts stay represented in `collect_previews` without any 1-2 s disappearance!
    frame(
        &mut app,
        &ctx,
        &view,
        0.15,
        vec![
            egui::Event::PointerMoved(rect.center() + egui::vec2(25.0, 0.0)),
            button(rect.center() + egui::vec2(25.0, 0.0), true),
            egui::Event::PointerMoved(rect.center() + egui::vec2(55.0, 0.0)),
            button(rect.center() + egui::vec2(55.0, 0.0), false),
        ],
    );
    let draft2_id = app.ui.world.draft.as_ref().expect("2nd stroke must begin immediately while 1st visual draft awaits Event::State").id;
    assert_ne!(draft2_id, draft_id);
    let (previews_both, local_live_2) = super::super::render::collect_previews(&app, &view, false, None);
    assert!(previews_both.iter().any(|p| p.stroke.id == draft_id), "1st retained visual draft must stay visible alongside 2nd stroke");
    assert!(previews_both.iter().any(|p| p.stroke.id == draft2_id), "2nd stroke draft must also render immediately");
    assert_eq!(local_live_2.first().map(|spec| spec.id), Some(draft2_id), "active draft must hold priority 0");
    assert!(local_live_2.iter().any(|spec| spec.id == draft_id), "1st retained visual draft must stay in LiveTileBrushRing specs");

    // Once rendered_world contains `draft_id`, collect_previews stops returning it and sync retires it cleanly.
    let mut world_with_stroke = (*app.session.worlds.active.as_ref().unwrap().display).clone();
    let stroke = previews.iter().find(|p| p.stroke.id == draft_id).unwrap().stroke.clone();
    let dev = app.session.worlds.account.as_ref().unwrap().device;
    world_with_stroke.strokes.insert(
        draft_id,
        photocraft_engine::scene::shared::SharedStroke { stroke, device: dev, provenance: None, visible: true, created_revision: 1, changed_revision: 1 },
    );
    let (previews_after, _) = super::super::render::collect_previews(&app, &view, false, Some(&world_with_stroke));
    assert!(!previews_after.iter().any(|p| p.stroke.id == draft_id));

    // Verify strict HIC-07 isolation: switching active canvas purges retained_visual_drafts.
    assert_eq!(app.ui.world.retained_visual_drafts.len(), 1);
    app.session.worlds.active = None;
    sync_frame(&mut app, &ctx, 0.16);
    assert!(app.ui.world.retained_visual_drafts.is_empty(), "retained visual drafts must never leak across canvas switches");
}

#[test]
fn cst09_paint_bucket_unclosed_area_shows_near_cursor_toast() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, ctx, view) = fixture();
    app.session.enable_worlds(dir.path().join("world.db"), Default::default()).unwrap();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    app.ui.world.tool = super::super::WorldTool::Fill;
    let pos = rect.center();
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    let toast = app.ui.world.cursor_toast.as_ref().expect("unclosed fill must set near-cursor toast");
    assert!(toast.0.contains("Area isn't closed on screen"), "unexpected toast text: {:?}", toast.0);
    assert_eq!(toast.1, pos);
}

#[test]
fn ui09_and_cst06_shared_canvas_toolbar_size_slider_width_and_blur_slider() {
    let (mut app, ctx, _view) = fixture();
    PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::default());

    // 1. Brush toolbar Size slider width >= 120 pt & inline range <= 500 px while DragValue handles > 500 px.
    super::super::select_world_tool(&mut app, crate::Tool::Brush);
    app.session.tools.brush.size = 1200.0;
    ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 200.0))), ..Default::default() }, |ui| {
        super::super::toolbar(&mut app, ui);
    })
    .textures_delta
    .clear();
    let brush_size_rect = crate::komaphone_workspace::control_rect(&ctx, "world.width").expect("brush size rect");
    assert!(brush_size_rect.width() >= 120.0, "Size slider + DragValue must be widened (>= 120 pt), got {}", brush_size_rect.width());
    assert_eq!(app.session.tools.brush.size, 1200.0, "500 px slider cap must not clamp >500 px brush.size values");

    // 2. Legacy WorldTool::Blender is mapped cleanly back to Brush and never exposes Blender UI controls.
    app.ui.world.tool = super::super::WorldTool::Blender;
    let screen = Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 260.0)));
    for t in [0.05, 0.1] {
        ctx.run_ui(egui::RawInput { screen_rect: screen, time: Some(t), ..Default::default() }, |ui| {
            super::super::toolbar(&mut app, ui);
        })
        .textures_delta
        .clear();
    }
    for removed in
        ["world.tool.blender", "world.blender.tune", "world.blender.strength", "world.blender.blurStrength", "world.blender.radius", "world.blender.colorRate"]
    {
        assert!(crate::komaphone_workspace::control_rect(&ctx, removed).is_none(), "{removed} must remain removed");
    }
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.brush.settings").is_some());
}

#[test]
fn cst16_sample_visible_pixel_reuses_prepared_index() {
    let (mut app, _ctx, view) = fixture();
    let display = Arc::clone(&app.session.worlds.active.as_ref().unwrap().display);
    let renderer = photocraft_engine::world_media::WorldRenderer::new(&display).unwrap();
    let expected_idx = Arc::clone(renderer.index());
    app.session.worlds.set_prepared_index(Arc::clone(&expected_idx));

    let sampled = super::super::render::sample_visible_pixel(&mut app, &view, [100.0, 100.0], 0).unwrap();
    assert_eq!(sampled, [1.0, 1.0, 1.0, 1.0], "blank paper must sample white");
    let after = app.session.worlds.prepared_index_for(&display).expect("prepared index must remain cached");
    assert!(Arc::ptr_eq(&after, &expected_idx), "sample_visible_pixel must reuse prepared WorldSceneIndex instead of rebuilding WorldRenderer::new");
}

#[test]
fn submitted_draft_without_pending_edits_becomes_stranded_after_error_clear() {
    let (mut app, ctx, view) = fixture();
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let pos = rect.center();
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    if let Some(draft) = app.ui.world.draft.as_mut() {
        draft.drawing = false;
        draft.submitted = true;
    }
    app.session.worlds.error = None;
    assert!(!app.session.worlds.has_pending_edits());

    ctx.run_ui(egui::RawInput { time: Some(0.2), ..Default::default() }, |ui| super::super::sync(&mut app, ui)).textures_delta.clear();
    assert!(!app.ui.world.draft.as_ref().unwrap().submitted, "orphaned submitted draft must drop submitted flag");
    assert!(app.ui.world.has_stranded_draft(), "orphaned submitted draft must surface as stranded instead of wedging silently");
}

#[test]
fn studio_brush_controls_commit_during_submitted_draft_and_slow_opacity_scrub() {
    let (mut app, ctx, view) = fixture();
    app.ui.komaphone.studio_mode = true;
    app.ui.world.tool = super::super::WorldTool::Brush;
    app.run("tools.setBrush", json!({"brush": {"size": 30.0, "opacity": 1.0}})).unwrap();
    let screen = Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 260.0)));

    // Put a draft in the brief in-flight `submitted` state (not drawing, not stranded).
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let c = rect.center();
    frame(&mut app, &ctx, &view, 0.05, vec![egui::Event::PointerMoved(c), button(c, true)]);
    frame(&mut app, &ctx, &view, 0.07, vec![button(c, false)]);
    if let Some(draft) = app.ui.world.draft.as_mut() {
        draft.drawing = false;
        draft.submitted = true;
    }

    for t in [0.1, 0.15] {
        ctx.run_ui(egui::RawInput { screen_rect: screen, time: Some(t), ..Default::default() }, |ui| super::super::toolbar(&mut app, ui))
            .textures_delta
            .clear();
    }
    let width_rect = crate::komaphone_workspace::control_rect(&ctx, "world.width").expect("world.width rect");
    let slider_mid = egui::pos2(width_rect.left() + 42.0, width_rect.center().y);
    let slider_left = egui::pos2(width_rect.left() + 2.0, width_rect.center().y);
    for (t, events) in [
        (0.2, vec![egui::Event::PointerMoved(slider_mid), button(slider_mid, true)]),
        (0.25, vec![egui::Event::PointerMoved(slider_left)]),
        (0.3, vec![button(slider_left, false)]),
        (0.35, vec![]),
    ] {
        ctx.run_ui(egui::RawInput { screen_rect: screen, time: Some(t), events, ..Default::default() }, |ui| super::super::toolbar(&mut app, ui))
            .textures_delta
            .clear();
    }
    assert!(app.session.tools.brush.size < 5.0, "size drag must commit instead of snapping back to 30, got {}", app.session.tools.brush.size);

    // Preset dropdown must also open instead of silently ignoring clicks during submitted draft.
    let preset_pos = crate::komaphone_workspace::control_rect(&ctx, "world.brush.preset").expect("world.brush.preset").center();
    for (t, pressed) in [(0.4, true), (0.45, false)] {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: screen,
                time: Some(t),
                events: vec![egui::Event::PointerMoved(preset_pos), button(preset_pos, pressed)],
                ..Default::default()
            },
            |ui| super::super::toolbar(&mut app, ui),
        )
        .textures_delta
        .clear();
    }
    assert!(app.ui.brush_picker.is_some(), "preset dropdown must open during submitted draft");
    app.ui.brush_picker = None;

    // Slow 1 px/frame opacity drag (speed = 0.5) must decrease opacity instead of rounding 99.5% back to 100%.
    app.ui.world.draft = None;
    let opac_pos = crate::komaphone_workspace::control_rect(&ctx, "world.opacity").expect("world.opacity").center();
    ctx.run_ui(
        egui::RawInput {
            screen_rect: screen,
            time: Some(0.5),
            events: vec![egui::Event::PointerMoved(opac_pos), button(opac_pos, true)],
            ..Default::default()
        },
        |ui| super::super::toolbar(&mut app, ui),
    )
    .textures_delta
    .clear();
    for step in 1..=12 {
        let p = egui::pos2(opac_pos.x - step as f32, opac_pos.y);
        ctx.run_ui(
            egui::RawInput { screen_rect: screen, time: Some(0.5 + step as f64 * 0.02), events: vec![egui::Event::PointerMoved(p)], ..Default::default() },
            |ui| super::super::toolbar(&mut app, ui),
        )
        .textures_delta
        .clear();
    }
    ctx.run_ui(
        egui::RawInput { screen_rect: screen, time: Some(0.8), events: vec![button(egui::pos2(opac_pos.x - 12.0, opac_pos.y), false)], ..Default::default() },
        |ui| super::super::toolbar(&mut app, ui),
    )
    .textures_delta
    .clear();
    assert!(app.session.tools.brush.opacity < 0.99, "1 px/frame opacity scrub must move below 1.0, got {}", app.session.tools.brush.opacity);
}

#[test]
fn right_dock_review_sliders_fit_without_clipping_and_checkpoint_review_has_no_raw_error() {
    use photocraft_engine::scene::shared::review::{Interval, ReviewState};
    let (mut app, ctx, _view) = fixture();
    let (cid, owner) = {
        let active = app.session.worlds.active.as_ref().unwrap();
        (active.info.canvas, active.info.owner)
    };
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = false;
    app.ui.world.active_drawer = super::super::WorldDockTab::World;
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        let mut world = (*active.canonical).clone();
        let op = photocraft_engine::scene::shared::WorldOp {
            id: photocraft_engine::scene::shared::OpId::new(&"aa".repeat(16)).unwrap(),
            canvas: cid,
            author: owner,
            device: app.session.worlds.account.as_ref().unwrap().device,
            sequence: 1,
            authority_epoch: 1,
            action: photocraft_engine::scene::shared::Edit::Rename { name: "Renamed".into(), expected_revision: 0 },
        };
        world.apply(&photocraft_engine::scene::shared::AcceptedOp { revision: 1, op }).unwrap();
        let ckpt_world = photocraft_engine::scene::shared::WorldState::from_checkpoint(world.to_checkpoint()).unwrap();
        active.info.name = "Renamed".into();
        active.info.revision = 1;
        active.canonical = Arc::new(ckpt_world.clone());
        active.display = Arc::new(ckpt_world);
        active.viewer.review = Some(ReviewState {
            canvas: cid,
            viewer: owner,
            baseline_revision: 0,
            reviewed_revision: 0,
            interval: Some(Interval { start_exclusive: 0, end_inclusive: 1, position: 1, playing: false, speed: 1.0, fractional_ms: 0.0 }),
        });
    }
    let screen = Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0)));
    ctx.run_ui(egui::RawInput { screen_rect: screen, time: Some(0.1), ..Default::default() }, |ui| {
        super::super::panels::right_dock(&mut app, ui);
    })
    .textures_delta
    .clear();
    let speed_r = crate::komaphone_workspace::control_rect(&ctx, "world.review.speed").expect("world.review.speed");
    let scrub_r = crate::komaphone_workspace::control_rect(&ctx, "world.review.scrub").expect("world.review.scrub");
    assert!(speed_r.right() <= 1280.0 - 4.0, "Playback speed slider clipped right edge: {speed_r:?}");
    assert!(scrub_r.right() <= 1280.0 - 4.0, "Revision slider clipped right edge: {scrub_r:?}");
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.review.loadHistory").is_some(), "Load earlier history button must appear");
    assert!(
        !app.ui.world.message.as_deref().unwrap_or_default().contains("Invalid shared canvas value"),
        "must not surface raw checkpoint replay error: {:?}",
        app.ui.world.message
    );
}

#[test]
fn hud_review_speed_popover_scales_with_interval_and_applies_high_speed() {
    use photocraft_engine::scene::shared::review::{Interval, ReviewState};
    let tmp = tempfile::tempdir().unwrap();
    let (mut app, ctx, _view) = fixture();
    let mut active = app.session.worlds.active.take().unwrap();
    let (cid, owner) = (active.info.canvas, active.info.owner);
    app.session.enable_worlds(tmp.path().join("world.db"), Default::default()).unwrap();
    app.session.world_open(cid).unwrap();
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = true;
    {
        let mut world = (*active.canonical).clone();
        world.revision = 11_500;
        active.info.revision = 11_500;
        active.canonical = Arc::new(world.clone());
        active.display = Arc::new(world);
        active.viewer.review = Some(ReviewState {
            canvas: cid,
            viewer: owner,
            baseline_revision: 0,
            reviewed_revision: 0,
            interval: Some(Interval { start_exclusive: 0, end_inclusive: 11_500, position: 0, playing: false, speed: 1.0, fractional_ms: 0.0 }),
        });
    }
    app.session.worlds.active = Some(active);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let step = |app: &mut PhotocraftApp, time: f64, events: Vec<egui::Event>| {
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), time: Some(time), events, ..Default::default() }, |ui| {
            super::super::hud::floating_overlays(app, ui.ctx(), screen);
        })
        .textures_delta
        .clear();
    };
    // Settle the bottom-centered floating transport pill layout before reading its button rect.
    step(&mut app, 0.10, vec![]);
    step(&mut app, 0.11, vec![]);
    assert!(app.session.is_enabled("komaphone.world.review.control"), "review.control must be enabled in test fixture");
    let speed_btn = crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed").expect("world.transport.speed");
    // Open the speed popover by clicking the HUD transport speed pill.
    step(
        &mut app,
        0.12,
        vec![
            egui::Event::PointerMoved(speed_btn.center()),
            egui::Event::PointerButton { pos: speed_btn.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
        ],
    );
    step(
        &mut app,
        0.14,
        vec![
            egui::Event::PointerMoved(speed_btn.center()),
            egui::Event::PointerButton { pos: speed_btn.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
        ],
    );
    step(&mut app, 0.16, vec![]);

    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed.slider").is_some(), "speed popover slider must appear");
    // Re-read preset rect after a settle frame so Popup's top-aligned Area has final coordinates.
    step(&mut app, 0.17, vec![]);
    let preset_512 =
        crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed.preset.512x").expect("11,500-revision review must expose 512x preset");
    assert!(
        crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed.preset.1024x").is_none(),
        "11,500-revision review should cap presets at 512x"
    );

    // Click the 512x preset and confirm it routes through komaphone.world.review.control.
    step(
        &mut app,
        0.18,
        vec![
            egui::Event::PointerMoved(preset_512.center()),
            egui::Event::PointerButton { pos: preset_512.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
        ],
    );
    step(
        &mut app,
        0.20,
        vec![
            egui::Event::PointerMoved(preset_512.center()),
            egui::Event::PointerButton { pos: preset_512.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
        ],
    );
    step(&mut app, 0.22, vec![]);
    let applied_speed = app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.as_ref().unwrap().speed;
    assert_eq!(applied_speed, 512.0, "clicking 512x preset must update review speed");

    // A small interval (100 revs) keeps presets capped at 8x while popover stays open.
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        active.viewer.review.as_mut().unwrap().interval =
            Some(Interval { start_exclusive: 0, end_inclusive: 100, position: 0, playing: false, speed: 1.0, fractional_ms: 0.0 });
    }
    step(&mut app, 0.24, vec![]);
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed.preset.8x").is_some());
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed.preset.16x").is_none());
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.transport.speed.preset.512x").is_none());

    // Right-dock review speed slider must not clip even when displaying max 4-digit speed (`4096x`).
    app.ui.world.sidebar_collapsed = false;
    app.ui.world.active_drawer = super::super::WorldDockTab::World;
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        active.viewer.review.as_mut().unwrap().interval =
            Some(Interval { start_exclusive: 0, end_inclusive: 11_500, position: 5_000, playing: false, speed: 4096.0, fractional_ms: 0.0 });
    }
    ctx.run_ui(egui::RawInput { screen_rect: Some(screen), time: Some(0.26), ..Default::default() }, |ui| {
        super::super::panels::right_dock(&mut app, ui);
    })
    .textures_delta
    .clear();
    let dock_speed_r = crate::komaphone_workspace::control_rect(&ctx, "world.review.speed").expect("right-dock world.review.speed");
    assert!(dock_speed_r.right() <= 1280.0 - 4.0, "High-speed dock slider clipped right edge: {dock_speed_r:?}");
}

#[test]
fn review_playback_clock_anchors_and_accumulates_across_unsettled_frames() {
    let mut ui = super::super::WorldUi::default();
    let cid = photocraft_engine::scene::CanvasId::new(&"11".repeat(16)).unwrap();

    // First playing frame anchors the clock without applying an idle backlog.
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 250, true), 0);
    // Settled frame advances by its exact delta.
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 16, true), 16);
    // Unsettled frames accumulate elapsed wall time, then drain smoothly capped at MAX_REVIEW_STEP_MS (33 ms/frame).
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 16, false), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 16, false), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 16, true), super::super::MAX_REVIEW_STEP_MS);
    assert_eq!(ui.review_pending_ms(), 15);
    // Remaining 15 ms drains cleanly on the next ready frame.
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 0, true), 15);
    assert_eq!(ui.review_pending_ms(), 0);
    // Long stalls clamp safely to MAX_REVIEW_CATCHUP_MS (120 ms) and drain in <= 33 ms steps.
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 250, false), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 250, false), 0);
    assert_eq!(ui.review_pending_ms(), super::super::MAX_REVIEW_CATCHUP_MS);
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 250, true), super::super::MAX_REVIEW_STEP_MS);
    assert_eq!(ui.review_pending_ms(), super::super::MAX_REVIEW_CATCHUP_MS - super::super::MAX_REVIEW_STEP_MS);
    // External scrub resets the accumulator cleanly.
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 0, true)), 40, false), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 4200, true)), 16, true), 0);
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 4200, true)), 16, true), 16);
    // Pause resets state.
    assert_eq!(ui.tick_review_clock(Some((cid, 11_500, 4200, false)), 16, true), 0);

    // Formatting sanity for high speeds and short durations.
    assert_eq!(super::super::hud::format_speed(0.25), "0.25x");
    assert_eq!(super::super::hud::format_speed(8.0), "8x");
    assert_eq!(super::super::hud::format_speed(512.0), "512x");
    assert_eq!(super::super::hud::format_speed(287.6), "288x");
    assert_eq!(super::super::hud::format_duration_short(0.4), "<1s");
    assert_eq!(super::super::hud::format_duration_short(11.2), "11s");
    assert_eq!(super::super::hud::format_duration_short(59.6), "1m");
    assert_eq!(super::super::hud::format_duration_short(90.0), "1.5m");
    assert_eq!(super::super::hud::format_duration_short(359.0), "6m");
    assert_eq!(super::super::hud::format_duration_short(11_500.0), "3.2h");
}

#[test]
fn tbf04_alpha_lock_blocks_eraser_with_cursor_toast_and_stamps_preserve_alpha_on_drafts() {
    let (mut app, ctx, view) = fixture();
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        let mut w = (*active.display).clone();
        w.layers[0].lock_alpha = true;
        active.display = Arc::new(w);
    }
    let rect = frame(&mut app, &ctx, &view, 0.0, vec![]);
    let pos = rect.center();

    // 1. Eraser on alpha-locked layer is blocked with immediate cursor toast and no draft.
    super::super::select_world_tool(&mut app, crate::Tool::Eraser);
    frame(&mut app, &ctx, &view, 0.1, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    assert!(app.ui.world.draft.is_none(), "Eraser must not start a draft on an alpha-locked layer");
    let toast = app.ui.world.cursor_toast.as_ref().expect("Eraser on alpha-locked layer must show cursor toast");
    assert_eq!(toast.0, ALPHA_LOCK_ERASER_TOAST);
    assert_eq!(toast.1, pos);

    // 2. Brush on alpha-locked layer succeeds, clears toast, stamps `preserve_alpha = true`,
    //    and propagates `preserve_alpha = true` into live & retained local brush previews.
    super::super::select_world_tool(&mut app, crate::Tool::Brush);
    frame(&mut app, &ctx, &view, 0.2, vec![egui::Event::PointerMoved(pos), button(pos, true)]);
    let draft = app.ui.world.draft.as_ref().expect("Brush must start a draft on an alpha-locked layer");
    assert!(draft.preserve_alpha, "Brush draft must stamp preserve_alpha=true");
    assert!(app.ui.world.cursor_toast.is_none());
    let (previews, local_brush) = super::super::render::collect_previews(&app, &view, false, None);
    assert_eq!(previews.len(), 1);
    assert!(previews[0].stroke.preserve_alpha, "live active draft preview must carry preserve_alpha=true");
    assert!(local_brush.first().is_some_and(|spec| spec.stroke.preserve_alpha), "local_brush_drafts must carry preserve_alpha=true");
    let retained_draft = app.ui.world.draft.take().unwrap();
    app.ui.world.retained_visual_drafts.push(super::super::RetainedVisualDraft { scope_gen: 1, draft: retained_draft, retained_at: web_time::Instant::now() });
    let (ret_previews, ret_local) = super::super::render::collect_previews(&app, &view, false, None);
    assert_eq!(ret_previews.len(), 1);
    assert!(ret_previews[0].stroke.preserve_alpha, "retained visual draft preview must carry preserve_alpha=true");
    assert!(ret_local.first().is_some_and(|spec| spec.stroke.preserve_alpha), "retained local_brush_drafts must carry preserve_alpha=true");
    app.ui.world.retained_visual_drafts.clear();

    // 3. Line and Shape drafts stamp `preserve_alpha = true`, build patches with `preserve_alpha = true`,
    //    and append `· Alpha locked` to their rubber-band readout text.
    super::super::select_world_tool_kind(&mut app, WorldTool::Line);
    app.ui.world.line.style = super::super::WorldLineStyle::Dashed;
    frame(&mut app, &ctx, &view, 0.3, vec![egui::Event::PointerMoved(pos), button(pos, true), egui::Event::PointerMoved(pos + egui::vec2(80.0, 0.0))]);
    let line_draft = app.ui.world.line_draft.as_deref().expect("line draft").clone();
    assert!(line_draft.preserve_alpha);
    assert!(super::super::line::line_readout_text(&line_draft, true).ends_with(" · Alpha locked"));
    let pid = scene::shared::PatchId::new(&"a".repeat(32)).unwrap();
    let (line_patch, _) = build_line_patch(&line_draft, pid, 1.0).unwrap();
    assert!(line_patch.preserve_alpha, "dashed line RasterPatch must carry preserve_alpha=true");
    app.ui.world.line_draft = None;

    super::super::select_world_tool_kind(&mut app, WorldTool::Rectangle);
    frame(&mut app, &ctx, &view, 0.4, vec![egui::Event::PointerMoved(pos), button(pos, true), egui::Event::PointerMoved(pos + egui::vec2(60.0, 40.0))]);
    let shape_draft = app.ui.world.shape_draft.as_deref().expect("shape draft").clone();
    assert!(shape_draft.preserve_alpha);
    assert!(super::super::shape::shape_readout_text(&shape_draft, shape_draft.effective_rect_screen(), true).ends_with(" · Alpha locked"));
    let (shape_patch, _) = build_shape_patch(&shape_draft, pid, 1.0).unwrap();
    assert!(shape_patch.preserve_alpha, "shape RasterPatch must carry preserve_alpha=true");
    app.ui.world.shape_draft = None;
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew06_presence_delta_gates_idle_frames_with_heartbeat_and_dispatches_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let (mut app, ctx, view) = fixture();
    app.session.enable_worlds(dir.path().join("world.db"), photocraft_room_client::ClientOptions::default()).unwrap();

    let count_presence = |app: &PhotocraftApp| -> usize { app.session.worlds.presence_requests_pending() };

    let rect = frame(&mut app, &ctx, &view, 1.0, vec![]);
    assert_eq!(count_presence(&app), 1, "initial frame must dispatch presence once");

    // 10 unchanged idle frames within the 1.0 s heartbeat window must dispatch 0 extra presence commands!
    for i in 1..=10 {
        frame(&mut app, &ctx, &view, 1.0 + f64::from(i) * 0.08, vec![]);
    }
    assert_eq!(count_presence(&app), 1, "unchanged idle frames within 1.0 s must suppress duplicate presence dispatches");

    // Advancing past the 1.0 s heartbeat dispatches exactly 1 idle heartbeat.
    frame(&mut app, &ctx, &view, 2.05, vec![]);
    assert_eq!(count_presence(&app), 2, "idle heartbeat >= 1.0 s must dispatch once");

    // Cursor movement within the heartbeat window dispatches immediately!
    let pos_a = rect.center();
    frame(&mut app, &ctx, &view, 2.10, vec![egui::Event::PointerMoved(pos_a)]);
    assert_eq!(count_presence(&app), 3, "cursor move must dispatch presence immediately");

    // Stationary cursor on subsequent frames is suppressed again!
    frame(&mut app, &ctx, &view, 2.15, vec![]);
    assert_eq!(count_presence(&app), 3, "stationary cursor within heartbeat must suppress duplicate dispatch");

    // Camera change dispatches immediately!
    let mut zoomed = view.clone();
    zoomed.camera.zoom = 1.5;
    frame(&mut app, &ctx, &zoomed, 2.20, vec![]);
    assert_eq!(count_presence(&app), 4, "camera change must dispatch presence immediately");

    // Starting a live stroke draft preview dispatches immediately!
    frame(&mut app, &ctx, &zoomed, 2.25, vec![button(pos_a, true)]);
    assert_eq!(count_presence(&app), 5, "live preview change must dispatch presence immediately");
}
