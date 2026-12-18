//! Focused unit and UI regression tests for Batch 8b (Shared Canvas & Brush UI polish).
use super::*;
use crate::theme::{ThemeKind, Tokens, contrast_ratio};
use egui::{Event, Key, Modifiers, PointerButton, Pos2, pos2, vec2};
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use scene::{
    OwnerId, Viewport, coordinates,
    shared::{DeviceId, WorldState},
    world_protocol::{CanvasSummary, Peer, Person, PreviewStyle},
};
use std::sync::Arc;

fn id_canvas(n: u128) -> CanvasId {
    CanvasId::new(&format!("{:032x}", 0x8B00_0000 + n)).unwrap()
}

fn id_owner(n: u128) -> OwnerId {
    OwnerId::new(&format!("{:032x}", 0x8B10_0000 + n)).unwrap()
}

fn id_device(n: u128) -> DeviceId {
    DeviceId::new(&format!("{:032x}", 0x8B20_0000 + n)).unwrap()
}

fn make_app(canvas_name: &str) -> (PhotocraftApp, egui::Context) {
    let cid = id_canvas(1);
    let me = id_owner(1);
    let dev = id_device(1);
    let world = Arc::new(WorldState::new(cid, me, canvas_name.into()).unwrap());
    let cam = coordinates::home(cid);
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.session.worlds.account = Some(Account { endpoint: "http://127.0.0.1:41234".into(), profile: me, device: dev });
    let summary = CanvasSummary {
        canvas: cid,
        owner: me,
        name: canvas_name.into(),
        initial_name: canvas_name.into(),
        revision: 3,
        epoch: 1,
        updated_ms: 0,
        import_origin: None,
    };
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: world.clone(),
        display: world,
        pending: 0,
        viewer: Viewer { camera: cam, bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    });
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, app.ui.theme);
    (app, ctx)
}

fn collect_texts(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<String>) {
    fn visit(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
            egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
            _ => {}
        }
    }
    for s in shapes {
        visit(&s.shape, out);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn make_sqlite_app(canvas_name: &str) -> (PhotocraftApp, egui::Context, tempfile::TempDir) {
    let cid = id_canvas(10);
    let me = id_owner(10);
    let dev = id_device(10);
    let tmp = tempfile::tempdir().unwrap();
    let mut session = photocraft_engine::Session::new();
    session.enable_worlds(tmp.path().join("worlds.sqlite"), Default::default()).unwrap();
    session.world_open(cid).unwrap();
    let world = Arc::new(WorldState::new(cid, me, canvas_name.into()).unwrap());
    let cam = coordinates::home(cid);
    let summary = CanvasSummary {
        canvas: cid,
        owner: me,
        name: canvas_name.into(),
        initial_name: canvas_name.into(),
        revision: 0,
        epoch: 1,
        updated_ms: 0,
        import_origin: None,
    };
    session.worlds.account = Some(Account { endpoint: "https://batch8b.example.invalid".into(), profile: me, device: dev });
    session.worlds.items = vec![summary.clone()];
    session.worlds.people = vec![Person { profile: me, display_name: "You".into() }];
    session.worlds.members = vec![scene::world_protocol::Member { profile: me, owner: true }];
    session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world),
        display: world,
        pending: 0,
        viewer: Viewer { camera: cam, bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    });
    let mut app = PhotocraftApp::new(session, crate::Services::default());
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, app.ui.theme);
    (app, ctx, tmp)
}

fn run_frame_sized(app: &mut PhotocraftApp, ctx: &egui::Context, size: egui::Vec2, time: f64, events: Vec<Event>) -> egui::FullOutput {
    let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(time), events, ..Default::default() };
    let mut out = ctx.run_ui(raw, |ui| show(app, ui));
    out.textures_delta.clear();
    out
}

fn run_frame(app: &mut PhotocraftApp, ctx: &egui::Context, time: f64, events: Vec<Event>) -> egui::FullOutput {
    run_frame_sized(app, ctx, vec2(1280.0, 720.0), time, events)
}

#[test]
fn cursor_toast_clears_on_camera_change_and_tool_switch() {
    let (mut app, ctx) = make_app("Toast Canvas");
    run_frame(&mut app, &ctx, 0.0, vec![]);
    let draw = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let center = draw.center();

    // Tool switch clears toast.
    app.ui.world.cursor_toast = Some(("Area isn't closed on screen".into(), center, web_time::Instant::now()));
    select_world_tool_kind(&mut app, WorldTool::Eraser);
    assert!(app.ui.world.cursor_toast.is_none(), "tool switch must clear cursor_toast");

    // Camera zoom mutation clears toast.
    app.ui.world.cursor_toast = Some(("Area isn't closed on screen".into(), center, web_time::Instant::now()));
    run_frame(
        &mut app,
        &ctx,
        0.1,
        vec![
            Event::PointerMoved(center),
            Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0.0, 2.0),
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(app.ui.world.cursor_toast.is_none(), "camera change must clear cursor_toast");
}

#[test]
fn shift_click_chains_straight_lines_and_scopes_to_canvas_and_layer() {
    let (mut app, ctx) = make_app("Chain Canvas");
    run_frame(&mut app, &ctx, 0.0, vec![]);
    let draw = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;
    let cam = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    let view = Viewport { camera: cam, width: draw.width() as u32, height: draw.height() as u32 };
    let p_a = draw.min + vec2(120.0, 140.0);
    let p_b = draw.min + vec2(260.0, 220.0);
    let world_a = coordinates::screen_to_point(&view, [120.0, 140.0]).unwrap();
    app.ui.world.last_stroke_end = Some((cid, 0, world_a, 0.65));

    run_frame(
        &mut app,
        &ctx,
        0.1,
        vec![Event::PointerMoved(p_b), Event::PointerButton { pos: p_b, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::SHIFT }],
    );
    let draft = app.ui.world.draft.as_ref().expect("chained draft started");
    assert_eq!(draft.stroke.points.len(), 2, "Shift-click seeds previous endpoint + clicked point");
    assert!((draft.samples[0].pressure - 0.65).abs() < 1e-4, "previous endpoint pressure retained");

    // Different active layer must NOT chain.
    app.ui.world.draft = None;
    app.session.worlds.active.as_mut().unwrap().viewer.active_layer = 2;
    run_frame(
        &mut app,
        &ctx,
        0.2,
        vec![Event::PointerMoved(p_a), Event::PointerButton { pos: p_a, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::SHIFT }],
    );
    let draft2 = app.ui.world.draft.as_ref().expect("un-chained draft started");
    assert_eq!(draft2.stroke.points.len(), 1, "Shift-click on another layer does not chain across layers");
}

#[test]
fn world_notice_enriches_trashed_name_expires_and_dismisses() {
    let (mut app, ctx) = make_app("Sunset Mural");
    run_frame(&mut app, &ctx, 0.0, vec![]);
    app.ui.world.message = None;
    app.session.worlds.error = None;
    app.ui.world.last_deleted_name = Some("Sunset Mural".into());
    app.session.worlds.active = None;
    app.session.worlds.notice = Some("Canvas moved to Trash. Its owner can restore the artwork and previous member list.".into());
    run_frame(&mut app, &ctx, 1.0, vec![]);
    run_frame(&mut app, &ctx, 1.05, vec![]);
    let enriched = app.session.worlds.notice.as_deref().unwrap_or_default();
    assert!(enriched.starts_with("\"Sunset Mural\" moved to Trash."), "expected canvas name in notice, got: {enriched}");

    // Clicking inline × dismisses the notice immediately.
    let x_rect = crate::komaphone_workspace::control_rect(&ctx, "world.notice.dismiss").expect("notice dismiss × button");
    run_frame(
        &mut app,
        &ctx,
        1.2,
        vec![
            Event::PointerMoved(x_rect.center()),
            Event::PointerButton { pos: x_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: x_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.session.worlds.notice.is_none(), "clicking dismiss clears worlds.notice");

    // TTL expires stale notice after WORLD_NOTICE_TTL_SECS.
    app.session.worlds.notice = Some("Temporary notice".into());
    run_frame(&mut app, &ctx, 2.0, vec![]);
    assert!(app.session.worlds.notice.is_some());
    run_frame(&mut app, &ctx, 2.0 + WORLD_NOTICE_TTL_SECS + 0.1, vec![]);
    assert!(app.session.worlds.notice.is_none(), "notice expires once TTL elapses");
}

#[test]
fn world_zoom_has_stable_fixed_width_and_updates_after_camera_change() {
    let (mut app, ctx) = make_app("Zoom Canvas");
    run_frame(&mut app, &ctx, 0.0, vec![]);
    let r1 = crate::komaphone_workspace::control_rect(&ctx, "world.zoom").expect("world.zoom");
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;
    app.session.worlds.active.as_mut().unwrap().viewer.camera =
        coordinates::target(cid, coordinates::center(&coordinates::home(cid)).unwrap(), 1, 12.345).unwrap();
    let out = run_frame(&mut app, &ctx, 0.1, vec![]);
    let r2 = crate::komaphone_workspace::control_rect(&ctx, "world.zoom").expect("world.zoom");
    assert_eq!(r1.width(), r2.width(), "monospace zoom slot keeps fixed width across 1.00× and 1,234.50×");
    let mut texts = Vec::new();
    collect_texts(&out.shapes, &mut texts);
    assert!(texts.iter().any(|t| t == "Zoom 1,234.50×"), "expected grouped zoom text: {texts:?}");
}

#[test]
fn ew29_eraser_status_and_no_active_canvas_gating_and_whole_px_size() {
    let (mut app, ctx) = make_app("EW29 Canvas");
    app.session.tools.brush.size = 24.0;
    run_frame(&mut app, &ctx, 0.0, vec![]);
    let out = run_frame(&mut app, &ctx, 0.05, vec![]);
    let mut texts = Vec::new();
    collect_texts(&out.shapes, &mut texts);
    assert!(!texts.iter().any(|t| t == "24.0"), "toolbar Size must not display trailing .0: {texts:?}");
    assert!(texts.iter().any(|t| t == "24"), "toolbar Size displays whole px integer: {texts:?}");

    // Eraser draft status.
    let draw = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    select_world_tool_kind(&mut app, WorldTool::Eraser);
    run_frame(
        &mut app,
        &ctx,
        0.1,
        vec![
            Event::PointerMoved(draw.center()),
            Event::PointerButton { pos: draw.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
        ],
    );
    assert_eq!(hud::full_status_text(&app), "Erasing · stroke in progress");

    // Brush draft status.
    app.ui.world.draft = None;
    select_world_tool_kind(&mut app, WorldTool::Brush);
    run_frame(
        &mut app,
        &ctx,
        0.2,
        vec![
            Event::PointerMoved(draw.center()),
            Event::PointerButton { pos: draw.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
        ],
    );
    assert_eq!(hud::full_status_text(&app), "Drawing · stroke in progress");

    // Without active canvas, toolbar and color swatches are not rendered/enabled.
    app.ui.world.draft = None;
    app.session.worlds.active = None;
    let empty_out = run_frame(&mut app, &ctx, 0.3, vec![]);
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.tool.brush").is_none());
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.color").is_none());
    let mut empty_texts = Vec::new();
    collect_texts(&empty_out.shapes, &mut empty_texts);
    let ver = format!("Komaphone v{}", env!("CARGO_PKG_VERSION"));
    assert!(empty_texts.iter().any(|t| t == &ver), "version string {ver} must be visible in Shared Canvases");
}

#[test]
fn trash_confirm_modal_opens_cancels_on_esc_and_danger_colors_meet_aa() {
    for kind in ThemeKind::ALL {
        let tctx = egui::Context::default();
        PhotocraftApp::setup_context(&tctx, kind);
        let tokens = Tokens::get(&tctx);
        let (fill, _border, fg) = panels::danger_button_colors(&tokens, true);
        assert!(contrast_ratio(fg, fill) >= 4.5, "danger button AA contrast failed for {kind:?}: {}", contrast_ratio(fg, fill));
    }

    #[cfg(not(target_arch = "wasm32"))]
    let (mut app, ctx, _tmp) = make_sqlite_app("Protected Canvas");
    #[cfg(target_arch = "wasm32")]
    let (mut app, ctx) = make_app("Protected Canvas");
    app.ui.world.active_drawer = WorldDockTab::World;
    run_frame(&mut app, &ctx, 0.0, vec![]);
    let hdr = crate::komaphone_workspace::control_rect(&ctx, "world.section.canvas").expect("Canvas options header");
    run_frame(
        &mut app,
        &ctx,
        0.1,
        vec![
            Event::PointerMoved(hdr.center()),
            Event::PointerButton { pos: hdr.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: hdr.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    run_frame(&mut app, &ctx, 0.15, vec![]);
    let del = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.delete").expect("Move canvas to Trash button");
    run_frame(
        &mut app,
        &ctx,
        0.2,
        vec![
            Event::PointerMoved(del.center()),
            Event::PointerButton { pos: del.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: del.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.ui.world.pending_trash.is_some(), "clicking Move canvas to Trash opens confirmation modal");
    assert!(app.session.worlds.active.is_some(), "canvas is not deleted before confirmation");

    run_frame(&mut app, &ctx, 0.25, vec![]);
    let out = run_frame(&mut app, &ctx, 0.3, vec![]);
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.trashConfirm.confirm").is_some());
    assert!(crate::komaphone_workspace::control_rect(&ctx, "world.trashConfirm.cancel").is_some());
    let mut texts = Vec::new();
    collect_texts(&out.shapes, &mut texts);
    assert!(texts.iter().any(|t| t.contains("Protected Canvas")), "modal quotes canvas name: {texts:?}");

    #[cfg(not(target_arch = "wasm32"))]
    {
        // Escape cancels modal without deleting.
        run_frame(&mut app, &ctx, 0.4, vec![Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }]);
        run_frame(&mut app, &ctx, 0.45, vec![]);
        assert!(app.ui.world.pending_trash.is_none());
        assert!(app.session.worlds.active.is_some());

        // Re-open and confirm: clears pending_trash and captures `last_deleted_name`.
        let del2 = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.delete").expect("Move canvas to Trash button");
        run_frame(
            &mut app,
            &ctx,
            0.5,
            vec![
                Event::PointerMoved(del2.center()),
                Event::PointerButton { pos: del2.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
                Event::PointerButton { pos: del2.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
            ],
        );
        run_frame(&mut app, &ctx, 0.55, vec![]);
        run_frame(&mut app, &ctx, 0.6, vec![]);
        let confirm = crate::komaphone_workspace::control_rect(&ctx, "world.trashConfirm.confirm").expect("confirm button");
        run_frame(
            &mut app,
            &ctx,
            0.65,
            vec![
                Event::PointerMoved(confirm.center()),
                Event::PointerButton { pos: confirm.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
                Event::PointerButton { pos: confirm.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
            ],
        );
        assert!(app.ui.world.pending_trash.is_none());
        assert_eq!(app.ui.world.last_deleted_name.as_deref(), Some("Protected Canvas"));
    }
}

#[test]
fn collaborator_chevron_f64_normalization_away_grace_and_active_layer_dot() {
    // f64::hypot handles huge deep-zoom offsets without overflowing f32.
    let dir = collaborators::normalize_delta_f64(3e200, 4e200).expect("normalizes huge delta");
    assert!((dir.x - 0.6).abs() < 1e-4 && (dir.y - 0.8).abs() < 1e-4);
    assert!(collaborators::pill_arrow_on_left(vec2(-0.5, 0.1)));
    assert!(!collaborators::pill_arrow_on_left(vec2(0.5, 0.1)));

    // Concave dart has notch behind tip and left/right wings behind notch.
    let (a, b) = collaborators::dart_triangles(pos2(100.0, 50.0), vec2(1.0, 0.0));
    assert_eq!(a[0], b[0]); // shared tip
    assert!(a[0].x > a[2].x && a[2].x > a[1].x, "dart is concave along +x");

    let (mut app, ctx) = make_app("Collab Canvas");
    let home = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    let bob = id_owner(9);
    let bob_dev = id_device(9);
    app.session.worlds.people.push(Person { profile: bob, display_name: "Bob".into() });
    let off_pt = coordinates::point(&home.region, [5000.0, 0.0]).unwrap();
    app.session.worlds.peers.push(Peer {
        profile: bob,
        device: bob_dev,
        camera: home.clone(),
        preview: vec![],
        cursor: Some(off_pt),
        stroke: Some(PreviewStyle {
            id: StrokeId::new(&"bb".repeat(16)).unwrap(),
            anchor: home.region,
            width: 6.0,
            color: scene::Srgba { rgba: [0.2, 0.4, 0.9, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 3,
        }),
        expires_at_ms: u64::MAX,
    });
    assert_eq!(collaborators::active_drawing_peers_on_layer(&app, 3).len(), 1);
    assert!(collaborators::active_drawing_peers_on_layer(&app, 0).is_empty());

    // Live cursor -> indicator is not away.
    run_frame(&mut app, &ctx, 1.0, vec![]);
    let view = Viewport { camera: home, width: 800, height: 600 };
    let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
    let inds = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
    assert_eq!(inds.len(), 1);
    assert!(!inds[0].away);

    // Cursor becomes None -> dimmed "away" pill during grace period, hidden after expiry.
    app.session.worlds.peers[0].cursor = None;
    run_frame(&mut app, &ctx, 2.0, vec![]);
    let away_inds = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
    assert_eq!(away_inds.len(), 1);
    assert!(away_inds[0].away);
    assert!(away_inds[0].name.contains("away"));

    run_frame(&mut app, &ctx, 2.0 + collaborators::PEER_AWAY_GRACE_SECS + 0.2, vec![]);
    assert!(collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view).is_empty(), "away pill hides after grace period");
}

#[test]
fn layers_panel_drag_badge_label_unlock_tooltip_fixed_slot_and_debounce() {
    assert_eq!(layers_panel::resolve_opacity_drag_stop(Some(0.4), 0.72, true), 0.72, "prefers new_val when changed");
    assert_eq!(layers_panel::resolve_opacity_drag_stop(Some(0.4), 0.72, false), 0.4, "falls back to dragged value when unchanged");
    assert_eq!(layers_panel::resolve_opacity_drag_stop(None, 0.72, false), 0.72);

    let (mut app, ctx) = make_app("Layers Canvas");
    let tall = vec2(1280.0, 1280.0);
    app.ui.world.active_drawer = WorldDockTab::Draw;
    // Use a tall viewport so all 8 layers + fixed notice slot + hiddenLayersBadge fit without scrolling,
    // and let initial sync latch the active canvas before simulating an active opacity drag.
    run_frame_sized(&mut app, &ctx, tall, 0.0, vec![]);
    app.ui.world.layer_opacity_drag = Some((0, 0.42));
    // Hide layer 1 so hiddenLayersBadge is rendered beneath the fixed notice slot.
    app.session.worlds.active.as_mut().unwrap().viewer.hidden_layers = 1 << 1;
    let out1 = run_frame_sized(&mut app, &ctx, tall, 0.05, vec![]);
    let mut texts1 = Vec::new();
    collect_texts(&out1.shapes, &mut texts1);
    assert!(texts1.iter().any(|t| t == "Opacity (shared)"), "inline shared label present: {texts1:?}");
    assert!(texts1.iter().any(|t| t == "42%"), "active layer row badge reflects live drag opacity: {texts1:?}");
    let badge_unlocked = crate::komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").expect("hiddenLayersBadge");

    // Lock active layer 0: notice appears inside the reserved slot so badge Y does not shift!
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        let mut w = (*active.display).clone();
        w.layers[0].locked = true;
        active.display = Arc::new(w);
    }
    let out2 = run_frame_sized(&mut app, &ctx, tall, 0.1, vec![]);
    let badge_locked = crate::komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").expect("hiddenLayersBadge");
    assert_eq!(badge_unlocked.top(), badge_locked.top(), "fixed notice slot prevents vertical shift when toggling lock");
    let mut texts2 = Vec::new();
    collect_texts(&out2.shapes, &mut texts2);
    assert!(texts2.iter().any(|t| t == "Layer is locked"));

    // Hovering locked layer lock icon shows "Unlock layer for everyone".
    let lock_rect = crate::komaphone_workspace::control_rect(&ctx, "world.layer.0.lock").expect("layer 0 lock button");
    run_frame_sized(&mut app, &ctx, tall, 0.2, vec![Event::PointerMoved(lock_rect.center())]);
    let mut tip_texts = Vec::new();
    for t in [0.7, 0.9, 1.2] {
        let o = run_frame_sized(&mut app, &ctx, tall, t, vec![]);
        tip_texts.clear();
        collect_texts(&o.shapes, &mut tip_texts);
        if tip_texts.iter().any(|s| s.contains("Unlock layer for everyone")) {
            break;
        }
    }
    assert!(tip_texts.iter().any(|s| s.contains("Unlock layer for everyone")), "locked tooltip flips: {tip_texts:?}");

    // Clicking Up twice coalesces into a single debounced pending_layer_order.
    let up0 = crate::komaphone_workspace::control_rect(&ctx, "world.layer.0.up").expect("layer 0 up");
    run_frame_sized(
        &mut app,
        &ctx,
        tall,
        2.0,
        vec![
            Event::PointerMoved(up0.center()),
            Event::PointerButton { pos: up0.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: up0.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    let pending = app.ui.world.pending_layer_order.expect("reorder queued for debounce");
    assert_eq!(pending.1[0], 1);
    assert_eq!(pending.1[1], 0);
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.layer_order[0], 0, "not committed before debounce");
}

#[test]
fn hardness_slot_stays_rendered_and_disabled_for_pencil_and_gallery_shows_owner_you() {
    let (mut app, ctx) = make_app("Polish Canvas");
    select_world_tool_kind(&mut app, WorldTool::Brush);
    run_frame(&mut app, &ctx, 0.0, vec![]);
    run_frame(&mut app, &ctx, 0.05, vec![]);
    let hard_brush = crate::komaphone_workspace::control_rect(&ctx, "world.hardness").expect("Hard slot visible for Brush");
    let flow_brush = crate::komaphone_workspace::control_rect(&ctx, "world.flow").expect("Flow slot visible for Brush");
    let lock_brush = crate::komaphone_workspace::control_rect(&ctx, "world.brush.lockWidth").expect("Lock slot visible for Brush");

    select_world_tool_kind(&mut app, WorldTool::Pencil);
    run_frame(&mut app, &ctx, 0.1, vec![]);
    run_frame(&mut app, &ctx, 0.15, vec![]);
    let hard_pencil = crate::komaphone_workspace::control_rect(&ctx, "world.hardness").expect("Hard slot stays present when disabled for Pencil");
    let flow_pencil = crate::komaphone_workspace::control_rect(&ctx, "world.flow").expect("Flow slot visible for Pencil");
    let lock_pencil = crate::komaphone_workspace::control_rect(&ctx, "world.brush.lockWidth").expect("Lock slot visible for Pencil");
    assert!((hard_brush.width() - hard_pencil.width()).abs() < 1.0, "Hard field keeps its width");
    assert!(((hard_brush.left() - flow_brush.right()) - (hard_pencil.left() - flow_pencil.right())).abs() < 1.0, "Hard slot gap from Flow stays stable");
    assert!(((lock_brush.left() - hard_brush.right()) - (lock_pencil.left() - hard_pencil.right())).abs() < 1.0, "Lock slot gap from Hard stays stable");

    app.ui.world.canvas_gallery_open = true;
    run_frame(&mut app, &ctx, 0.2, vec![]);
    let out = run_frame(&mut app, &ctx, 0.25, vec![]);
    let mut texts = Vec::new();
    collect_texts(&out.shapes, &mut texts);
    assert!(texts.iter().any(|t| t.contains("Owner: You") && t.contains("synced")), "gallery card shows Owner: You · synced: {texts:?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn debounced_layer_edits_cancel_on_regrab_and_flush_on_close_and_open() {
    let (mut app, ctx, _tmp) = make_sqlite_app("Debounce Flush Canvas");
    run_frame(&mut app, &ctx, 0.0, vec![]);
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;

    // 1. Re-grabbing the opacity slider within the 300 ms debounce cancels the stale pending commit.
    app.ui.world.pending_layer_opacity = Some((cid, 1, 0.25, 0.3));
    app.ui.world.layer_opacity_drag = Some((1, 0.80));
    layers_panel::flush_due_layer_edits(&mut app, &ctx, 0.5);
    assert!(app.ui.world.pending_layer_opacity.is_none(), "stale pending opacity cleared while re-dragging same layer");
    assert!((app.session.worlds.active.as_ref().unwrap().display.layers[1].opacity - 1.0).abs() < 1e-4, "stale intermediate opacity must not commit mid-drag");
    app.ui.world.layer_opacity_drag = None;

    // 2. Closing Shared Canvases flushes still-pending opacity and reorder edits immediately.
    app.ui.world.pending_layer_opacity = Some((cid, 2, 0.55, 5.0));
    app.ui.world.pending_layer_order = Some((cid, [1, 0, 2, 3, 4, 5, 6, 7], 5.0));
    clear_closed_state(&mut app, &ctx);
    assert!(app.ui.world.pending_layer_opacity.is_none());
    assert!(app.ui.world.pending_layer_order.is_none());
    let active = app.session.worlds.active.as_ref().unwrap();
    assert!((active.display.layers[2].opacity - 0.55).abs() < 1e-4, "pending opacity flushed on close");
    assert_eq!(&active.display.layer_order[0..2], &[1, 0], "pending reorder flushed on close");

    // 3. Opening another canvas flushes pending layer edits on the outgoing canvas before switching.
    app.ui.world.pending_layer_opacity = Some((cid, 3, 0.35, 10.0));
    let _ = run(&mut app, "komaphone.world.open", json!({ "canvas": id_canvas(99) }));
    assert!(app.ui.world.pending_layer_opacity.is_none());
    if let Some(a) = app.session.worlds.active.as_ref()
        && a.info.canvas == cid
    {
        assert!((a.display.layers[3].opacity - 0.35).abs() < 1e-4, "pending opacity flushed before open");
    }

    // 4. Account transition clears pending edits without flushing across accounts.
    app.session.worlds.active = Some(active_clone_with_cid(cid, id_owner(10)));
    app.ui.world.pending_layer_opacity = Some((cid, 4, 0.15, 20.0));
    app.session.worlds.account.as_mut().unwrap().profile = id_owner(42);
    sync_account_transition(&mut app);
    assert!(app.ui.world.pending_layer_opacity.is_none());
    assert!((app.session.worlds.active.as_ref().unwrap().display.layers[4].opacity - 1.0).abs() < 1e-4);
}

#[cfg(not(target_arch = "wasm32"))]
fn active_clone_with_cid(cid: CanvasId, owner: OwnerId) -> Canvas {
    let world = Arc::new(WorldState::new(cid, owner, "Fresh".into()).unwrap());
    Canvas {
        info: CanvasSummary {
            canvas: cid,
            owner,
            name: "Fresh".into(),
            initial_name: "Fresh".into(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
            import_origin: None,
        },
        canonical: Arc::clone(&world),
        display: world,
        pending: 0,
        viewer: Viewer { camera: coordinates::home(cid), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    }
}
