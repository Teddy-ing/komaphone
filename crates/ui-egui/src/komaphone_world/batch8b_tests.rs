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
            preserve_alpha: false,
        }),
        expires_at_ms: u64::MAX,
        active_layer: 0,
    });
    let layer3_peers = collaborators::layer_peer_indicators(&app, 1.0, 3);
    assert_eq!(layer3_peers.len(), 1);
    assert!(layer3_peers[0].drawing && !layer3_peers[0].away);
    assert!(collaborators::layer_peer_indicators(&app, 1.0, 0).is_empty());

    // Live cursor -> indicator is not away.
    run_frame(&mut app, &ctx, 1.0, vec![]);
    let view = Viewport { camera: home, width: 800, height: 600 };
    let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));
    let inds = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
    assert_eq!(inds.len(), 1);
    assert!(!inds[0].away);

    // Cursor becomes None -> 3-phase hysteresis (`S-03a`):
    // Phase 1: Active dwell at `last_cursor` for `PEER_AWAY_ENTER_SECS` (never flaps to `· away`).
    app.session.worlds.peers[0].cursor = None;
    run_frame(&mut app, &ctx, 2.0, vec![]);
    let dwell_inds = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
    assert_eq!(dwell_inds.len(), 1);
    assert!(!dwell_inds[0].away, "initial cursor-none must stay in active dwell");
    assert!(!dwell_inds[0].name.contains("away"));

    run_frame(&mut app, &ctx, 2.0 + collaborators::PEER_AWAY_ENTER_SECS - 0.5, vec![]);
    let mid_dwell = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
    assert_eq!(mid_dwell.len(), 1);
    assert!(!mid_dwell[0].away, "brief cursor-to-dock trip (< PEER_AWAY_ENTER_SECS) must not flip to away");

    // Phase 2: Sustained cursor-none past `PEER_AWAY_ENTER_SECS` -> dimmed `· away` for `PEER_AWAY_GRACE_SECS`.
    run_frame(&mut app, &ctx, 2.0 + collaborators::PEER_AWAY_ENTER_SECS + 0.1, vec![]);
    let away_inds = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
    assert_eq!(away_inds.len(), 1);
    assert!(away_inds[0].away);
    assert!(away_inds[0].name.contains("away"));

    // Phase 3: Hidden after `PEER_AWAY_ENTER_SECS + PEER_AWAY_GRACE_SECS`.
    run_frame(&mut app, &ctx, 2.0 + collaborators::PEER_AWAY_ENTER_SECS + collaborators::PEER_AWAY_GRACE_SECS + 0.2, vec![]);
    assert!(collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view).is_empty(), "away pill hides after enter + grace period");
}

#[test]
fn s03a_brief_cursor_pulses_never_flap_offscreen_pill_to_away() {
    let (mut app, ctx) = make_app("Away Hysteresis Canvas");
    let canvas = app.session.worlds.active.as_ref().unwrap().info.canvas;
    let home = scene::coordinates::home(canvas);
    let peer_profile = OwnerId::new(&"b".repeat(32)).unwrap();
    let peer_device = DeviceId::new(&"c".repeat(32)).unwrap();
    let far_pt = coordinates::point(&home.region, [2500.0, 0.0]).unwrap();
    app.session.worlds.peers.push(Peer {
        profile: peer_profile,
        device: peer_device,
        camera: home.clone(),
        preview: vec![],
        cursor: Some(far_pt),
        stroke: None,
        expires_at_ms: u64::MAX,
        active_layer: 0,
    });
    let view = Viewport { camera: home, width: 800, height: 600 };
    let rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0));

    let mut t = 1.0_f64;
    run_frame(&mut app, &ctx, t, vec![]);
    // Simulate repeated 0.3 s – 1.0 s None/Some cursor-to-dock pulses.
    for gap in [0.3_f64, 0.7, 1.0, 0.5, 0.9] {
        app.session.worlds.peers[0].cursor = None;
        t += 0.05;
        run_frame(&mut app, &ctx, t, vec![]);
        t += gap;
        run_frame(&mut app, &ctx, t, vec![]);
        let inds = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
        assert_eq!(inds.len(), 1);
        assert!(!inds[0].away, "gap={gap}s must stay active without flapping to away");
        assert!(!inds[0].name.contains("away"));

        app.session.worlds.peers[0].cursor = Some(far_pt);
        t += 0.2;
        run_frame(&mut app, &ctx, t, vec![]);
        let inds_back = collaborators::offscreen_peer_indicators(&app, &ctx, rect, &view);
        assert_eq!(inds_back.len(), 1);
        assert!(!inds_back[0].away);
    }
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

#[test]
fn tbf01_paint_bucket_defaults_all_layers_toggle_and_view_prefs_roundtrip() {
    // 1. Default WorldUi uses sample_all_layers=false and expand=0.
    let (mut app, ctx) = make_app("Bucket Canvas");
    assert!(!app.ui.world.fill_all_layers, "Shared Canvas Paint Bucket must default All layers=false");
    assert_eq!(app.ui.world.fill_expand, 0, "Shared Canvas Paint Bucket must default expand=0");
    assert_eq!(app.ui.world.fill_tolerance, 32);
    assert!(app.ui.world.fill_anti_alias);

    // 2. Clicking the All layers checkbox toggles fill_expand 0 <-> 1.
    select_world_tool_kind(&mut app, WorldTool::Fill);
    run_frame(&mut app, &ctx, 0.0, vec![]);
    run_frame(&mut app, &ctx, 0.05, vec![]);
    let all_rect = crate::komaphone_workspace::control_rect(&ctx, "world.fill.allLayers").expect("world.fill.allLayers");
    let click = |app: &mut PhotocraftApp, t: f64| {
        run_frame(
            app,
            &ctx,
            t,
            vec![
                Event::PointerMoved(all_rect.center()),
                Event::PointerButton { pos: all_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
                Event::PointerButton { pos: all_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
            ],
        );
    };
    click(&mut app, 0.1);
    assert!(app.ui.world.fill_all_layers, "All layers toggled on");
    assert_eq!(app.ui.world.fill_expand, 1, "toggling All layers on must switch default expand to 1");
    click(&mut app, 0.2);
    assert!(!app.ui.world.fill_all_layers, "All layers toggled back off");
    assert_eq!(app.ui.world.fill_expand, 0, "toggling All layers off must switch default expand back to 0");

    // 3. Preferences::komaphone_view persistence + restore round-trip for all 4 fill fields.
    app.ui.world.fill_tolerance = 48;
    app.ui.world.fill_expand = 2;
    app.ui.world.fill_anti_alias = false;
    app.ui.world.fill_all_layers = true;
    persist_view_prefs(&mut app, &ctx);
    let saved = app.session.prefs().komaphone_view.clone();
    assert!(saved.is_object(), "non-default fill prefs must serialize into komaphone_view");

    let mut restored_app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    restored_app.session.prefs.edit(|p| p.komaphone_view = saved);
    restore_view_prefs(&mut restored_app);
    assert_eq!(restored_app.ui.world.fill_tolerance, 48);
    assert_eq!(restored_app.ui.world.fill_expand, 2);
    assert!(!restored_app.ui.world.fill_anti_alias);
    assert!(restored_app.ui.world.fill_all_layers);
}

#[test]
fn tbf03_presets_grid_autoscrolls_on_active_preset_change_and_shows_override_tooltip() {
    let (mut app, ctx) = make_app("Presets Dock Canvas");
    app.ui.world.active_drawer = WorldDockTab::Draw;
    // Pick a preset near the bottom of the non-blender preset list.
    let non_blenders: Vec<String> =
        app.session.tools.presets.iter().filter(|p| !crate::komaphone_workspace::is_blender_preset(p)).map(|p| p.name.clone()).collect();
    assert!(non_blenders.len() >= 12, "expected many built-in presets to require scrolling");
    let first = non_blenders[0].clone();
    let last = non_blenders.last().unwrap().clone();

    // Start on first preset at top.
    assert!(crate::komaphone_presets::select_preset(&mut app, &first, true));
    let compact = vec2(1280.0, 680.0);
    run_frame_sized(&mut app, &ctx, compact, 0.0, vec![]);
    run_frame_sized(&mut app, &ctx, compact, 0.05, vec![]);

    // Select last preset (off-screen at bottom) and verify auto-scroll brings its tile into view.
    assert!(crate::komaphone_presets::select_preset(&mut app, &last, true));
    app.run("tools.setBrush", json!({ "brush": { "size": 43.0, "opacity": 0.50, "mode": "ColorBurn" } })).unwrap();
    crate::komaphone_presets::sync_from_session(&mut app);
    run_frame_sized(&mut app, &ctx, compact, 0.1, vec![]);
    run_frame_sized(&mut app, &ctx, compact, 0.15, vec![]);
    let tile_rect = crate::komaphone_workspace::control_rect(&ctx, &format!("dock.preset.{last}")).expect("auto-scrolled last preset tile must be visible");

    // Hover the modified preset tile and verify its tooltip enumerates concrete overridden fields.
    run_frame_sized(&mut app, &ctx, compact, 0.2, vec![Event::PointerMoved(tile_rect.center())]);
    let mut texts = Vec::new();
    for step in 1..=14 {
        let t = 0.2 + step as f64 * 0.08;
        let out = run_frame_sized(&mut app, &ctx, compact, t, vec![]);
        texts.clear();
        collect_texts(&out.shapes, &mut texts);
        if texts.iter().any(|s| s.contains("Modified:") && s.contains("Color Burn")) {
            break;
        }
    }
    assert!(
        texts.iter().any(|s| s.contains("Modified:") && s.contains("Color Burn") && s.contains("50%") && s.contains("43 px")),
        "modified preset tooltip must list concrete overridden fields: {texts:?}"
    );
}

#[test]
fn udb01_hue_cube_in_komaphone_dock_keeps_hex_rgb_on_single_row_and_reclaims_height() {
    let (mut app, ctx) = make_app("HueCube Dock Canvas");
    app.ui.world.active_drawer = WorldDockTab::Draw;
    app.ui.color_panel.mode = crate::state::ColorPanelMode::HueCube;
    app.ui.komaphone.dock.color_mode_initialized = true;
    app.session.tools.foreground = [0.25, 0.50, 0.75, 1.0];

    let size = vec2(1280.0, 900.0);
    run_frame_sized(&mut app, &ctx, size, 0.0, vec![]);
    let out = run_frame_sized(&mut app, &ctx, size, 0.05, vec![]);

    let dock_left = size.x - crate::komaphone_dock::DEFAULT_DOCK_WIDTH;
    let split0 = crate::komaphone_workspace::control_rect(&ctx, "dock.split.0").expect("dock.split.0");

    // Find the #, R, G, B labels rendered inside the Color pane above dock.split.0.
    let mut positions: std::collections::BTreeMap<String, Pos2> = std::collections::BTreeMap::new();
    fn scan_labels(shape: &egui::Shape, dock_left: f32, max_y: f32, out: &mut std::collections::BTreeMap<String, Pos2>) {
        match shape {
            egui::Shape::Text(t) => {
                let txt = t.galley.text();
                if matches!(txt, "#" | "R" | "G" | "B") && t.pos.x >= dock_left - 2.0 && t.pos.y <= max_y {
                    out.entry(txt.to_owned()).or_insert(t.pos);
                }
            }
            egui::Shape::Vec(v) => v.iter().for_each(|s| scan_labels(s, dock_left, max_y, out)),
            _ => {}
        }
    }
    for cs in &out.shapes {
        scan_labels(&cs.shape, dock_left, split0.top(), &mut positions);
    }
    for key in ["#", "R", "G", "B"] {
        assert!(positions.contains_key(key), "missing `{key}` readout label in HueCube dock: {positions:?}");
    }
    let y_hash = positions["#"].y;
    for key in ["R", "G", "B"] {
        let dy = (positions[key].y - y_hash).abs();
        assert!(dy <= 2.0, "UDB-01: `{key}` wrapped onto a second line (dy={dy:.1} px): {positions:?}");
    }

    // Verify SV square reclaimed vertical height (close to body_h rather than losing 58 px to internal wrapped readout).
    let fill_h = ctx.data(|d| d.get_temp::<f32>(crate::panels::color_field_fill_id())).expect("color_field_fill_id");
    let mut sv_h = 0.0_f32;
    for cs in &out.shapes {
        if let egui::Shape::Mesh(m) = &cs.shape {
            let b = m.calc_bounds();
            if b.left() >= dock_left - 2.0 && b.bottom() <= split0.top() + 2.0 && b.width() >= 60.0 {
                sv_h = sv_h.max(b.height());
            }
        }
    }
    assert!(sv_h >= fill_h - 4.0, "HueCube SV square must reclaim vertical height (sv_h={sv_h:.1} vs fill_h={fill_h:.1})");
}

#[test]
fn udb03_cmyk_gamut_warning_hidden_in_komaphone_and_present_in_advanced_editor() {
    let run_color_field = |komaphone_mode: bool| -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        PhotocraftApp::setup_context(&ctx, ThemeKind::ALL[0]);
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = komaphone_mode;
        app.ui.world.open = komaphone_mode;
        app.ui.color_panel.mode = crate::state::ColorPanelMode::HueCube;
        // Highly saturated RGB #FF1B1B is out of CMYK print gamut.
        app.session.tools.foreground = [1.0, 0.105, 0.105, 1.0];
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320.0, 320.0))), ..Default::default() }, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.data_mut(|d| d.insert_temp(crate::panels::color_field_fill_id(), 220.0_f32));
                crate::panels::color_field(&mut app, ui);
            });
        });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        collect_texts(&out.shapes, &mut texts);
        // Inspect accessibility node labels (gamut alert button carries "Out of gamut" label).
        let mut labels = texts;
        if let Some(a11y) = out.platform_output.accesskit_update {
            for (_, node) in a11y.nodes {
                if let Some(lbl) = node.label() {
                    labels.push(lbl.to_owned());
                }
            }
        }
        labels
    };

    let koma_labels = run_color_field(true);
    assert!(
        !koma_labels.iter().any(|l| l.contains("Out of gamut") || l.contains("gamut")),
        "Komaphone Shared Canvas must NOT show CMYK gamut alert: {koma_labels:?}"
    );

    let adv_labels = run_color_field(false);
    assert!(
        adv_labels.iter().any(|l| l.contains("gamut") || l.contains("Out of gamut") || l.contains("⚠")),
        "Advanced Editor must keep CMYK gamut alert active: {adv_labels:?}"
    );
}

#[test]
fn udb04_hidden_layers_badge_pinned_unclipped_below_scroll_area_on_300px_pane() {
    let (mut app, ctx) = make_app("Compact Layers Pane");
    app.ui.world.active_drawer = WorldDockTab::Draw;
    // Set Layers pane directly to 300 px height by testing layers_panel inside a bounded 254x300 child pane.
    for hidden_mask in [1u8 << 1, (1u8 << 1) | (1u8 << 3)] {
        app.session.worlds.active.as_mut().unwrap().viewer.hidden_layers = hidden_mask;
        let pane_rect = Rect::from_min_size(pos2(10.0, 10.0), vec2(254.0, 300.0));
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 400.0))), ..Default::default() }, |ui| {
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(pane_rect).layout(egui::Layout::top_down(egui::Align::Min)));
            child.set_clip_rect(pane_rect);
            layers_panel::show(&mut app, &mut child, true);
        });
        out.textures_delta.clear();
        let badge = crate::komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").expect("world.hiddenLayersBadge must be present");
        assert!(
            badge.top() >= pane_rect.top() - 0.5 && badge.bottom() <= pane_rect.bottom() + 0.5,
            "UDB-04: hiddenLayersBadge ({badge:?}) clipped outside 300px pane ({pane_rect:?})"
        );
        assert!(badge.height() >= 21.5, "hiddenLayersBadge must keep full 22 px height, got {}", badge.height());
        let mut texts = Vec::new();
        collect_texts(&out.shapes, &mut texts);
        let expected = format!("{} hidden — Show all", hidden_mask.count_ones());
        assert!(texts.iter().any(|t| t == &expected), "expected `{expected}` in {texts:?}");
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn udb05_advanced_editor_uses_komaphone_branding_when_local_projects_available() {
    let tmp = tempfile::tempdir().unwrap();
    let mut session = photocraft_engine::Session::new();
    session.enable_local_projects(tmp.path().join("projects.sqlite3"), Default::default()).unwrap();
    assert!(session.local_projects.available());

    let mut app = PhotocraftApp::new(session, crate::Services::default());
    app.ui.komaphone.enabled = false;
    app.custom_titlebar = true;
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, ThemeKind::ALL[0]);

    let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0))), ..Default::default() }, |ui| {
        crate::panels::title_bar(&mut app, ui);
        egui::CentralPanel::default().show(ui, |ui| {
            crate::canvas::show_start_screen_for_test(&mut app, ui);
        });
    });
    out.textures_delta.clear();
    let mut texts = Vec::new();
    collect_texts(&out.shapes, &mut texts);
    assert!(texts.iter().any(|t| t == "Komaphone"), "Advanced Editor must show Komaphone branding: {texts:?}");
    for forbidden in ["PhotoCraft", "ArtCraft", "Join us on Discord"] {
        assert!(!texts.iter().any(|t| t.contains(forbidden)), "Komaphone Advanced Editor must omit `{forbidden}`: {texts:?}");
    }

    // Standalone upstream mode (local_projects unavailable) retains upstream branding.
    let mut upstream = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
    upstream.ui.komaphone.enabled = false;
    upstream.custom_titlebar = true;
    let mut out_up = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 800.0))), ..Default::default() }, |ui| {
        crate::panels::title_bar(&mut upstream, ui);
        egui::CentralPanel::default().show(ui, |ui| {
            crate::canvas::show_start_screen_for_test(&mut upstream, ui);
        });
    });
    out_up.textures_delta.clear();
    let mut up_texts = Vec::new();
    collect_texts(&out_up.shapes, &mut up_texts);
    assert!(up_texts.iter().any(|t| t == "PhotoCraft"), "upstream standalone mode must remain intact: {up_texts:?}");
}

#[test]
fn udb09_brush_settings_window_stays_below_header_and_studio_pill_even_with_persisted_top_pos() {
    let (mut app, ctx) = make_app("Brush Settings Bounds");
    app.ui.panels.brush_settings = true;
    let size = vec2(1280.0, 800.0);

    // 1. Fresh spawn in Komaphone mode.
    let run_with_brush_window = |app: &mut PhotocraftApp, t: f64| {
        let input = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(t), ..Default::default() };
        let mut out = ctx.run_ui(input, |ui| {
            show(app, ui);
            crate::panels::brush_panel::window(app, ui.ctx());
        });
        out.textures_delta.clear();
    };
    run_with_brush_window(&mut app, 0.0);
    run_with_brush_window(&mut app, 0.05);

    let win_id = egui::Id::unique("brush-settings");
    let win_rect = ctx.memory(|m| m.area_rect(win_id)).expect("brush-settings window rect");
    let pill_bottom = crate::komaphone_workspace::control_rect(&ctx, "world.brush.preset").map_or(84.0, |r| r.bottom());
    assert!(win_rect.top() >= 44.0 + 50.0, "fresh Brush Settings top ({}) must sit below header + studio pill", win_rect.top());
    assert!(win_rect.top() > pill_bottom, "fresh Brush Settings top ({}) must stay strictly below world-studio-pill ({pill_bottom})", win_rect.top());

    // 2. Seed persisted window memory at pos=(640, 0) (overlapping top bar) and assert constrain_to clamps it below!
    let seed_input = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(0.08), ..Default::default() };
    let mut seed_out = ctx.run_ui(seed_input, |ui| {
        egui::Area::new(win_id).fixed_pos(pos2(640.0, 0.0)).show(ui.ctx(), |ui| {
            ui.allocate_exact_size(vec2(300.0, 200.0), egui::Sense::hover());
        });
    });
    seed_out.textures_delta.clear();
    run_with_brush_window(&mut app, 0.1);
    run_with_brush_window(&mut app, 0.15);
    let clamped = ctx.memory(|m| m.area_rect(win_id)).expect("clamped brush-settings rect");
    assert!(clamped.top() >= 44.0 + 50.0, "persisted pos=(640, 0) must clamp strictly below header + studio pill, got {}", clamped.top());
    assert!(clamped.top() > pill_bottom, "persisted pos=(640, 0) must stay below world-studio-pill ({pill_bottom}), got {}", clamped.top());
}

#[test]
fn s01_top_bar_new_badge_ignores_local_edits_and_counts_remote_edits() {
    let (mut app, ctx) = make_app("CatchUp Badge Canvas");
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;
    let me = id_owner(1);
    let my_dev = id_device(1);
    let peer = id_owner(2);
    let peer_dev = id_device(2);

    let mut world = WorldState::new(cid, me, "CatchUp Badge Canvas".into()).unwrap();
    let make_stroke = |n: u8, author: OwnerId| scene::Stroke {
        id: StrokeId::new(&format!("{n:032x}")).unwrap(),
        canvas: cid,
        owner: author,
        revision: 0,
        layer: 0,
        anchor: scene::RegionKey::default(),
        width: 4.0,
        color: scene::Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
        erase: false,
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        brush: None,
        samples: None,
        preserve_alpha: false,
    };
    // Local stroke + local undo.
    world
        .apply(&scene::shared::AcceptedOp {
            revision: 1,
            op: scene::shared::WorldOp {
                id: scene::shared::OpId::new(&format!("{:032x}", 10u8)).unwrap(),
                canvas: cid,
                author: me,
                device: my_dev,
                sequence: 1,
                authority_epoch: 1,
                action: scene::shared::Edit::AddStroke { stroke: make_stroke(10, me) },
            },
        })
        .unwrap();
    world
        .apply(&scene::shared::AcceptedOp {
            revision: 2,
            op: scene::shared::WorldOp {
                id: scene::shared::OpId::new(&format!("{:032x}", 11u8)).unwrap(),
                canvas: cid,
                author: me,
                device: my_dev,
                sequence: 2,
                authority_epoch: 1,
                action: scene::shared::Edit::SetStrokeVisible { stroke: StrokeId::new(&format!("{:032x}", 10u8)).unwrap(), visible: false },
            },
        })
        .unwrap();

    let review = scene::shared::review::ReviewState::first_visit(cid, me, 0).unwrap();
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        active.canonical = Arc::new(world.clone());
        active.display = Arc::new(world.clone());
        active.viewer.review = Some(review);
    }
    let out1 = run_frame(&mut app, &ctx, 0.0, vec![]);
    let mut texts1 = Vec::new();
    collect_texts(&out1.shapes, &mut texts1);
    assert!(!texts1.iter().any(|t| t.ends_with(" new")), "local strokes and undos must NOT show `N new` badge: {texts1:?}");

    // Remote stroke increments badge to `1 new`.
    world
        .apply(&scene::shared::AcceptedOp {
            revision: 3,
            op: scene::shared::WorldOp {
                id: scene::shared::OpId::new(&format!("{:032x}", 12u8)).unwrap(),
                canvas: cid,
                author: peer,
                device: peer_dev,
                sequence: 1,
                authority_epoch: 1,
                action: scene::shared::Edit::AddStroke { stroke: make_stroke(12, peer) },
            },
        })
        .unwrap();
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        active.canonical = Arc::new(world.clone());
        active.display = Arc::new(world);
    }
    let out2 = run_frame(&mut app, &ctx, 0.1, vec![]);
    let mut texts2 = Vec::new();
    collect_texts(&out2.shapes, &mut texts2);
    assert!(texts2.iter().any(|t| t == "1 new"), "remote stroke must display `1 new` badge: {texts2:?}");
}

#[test]
fn udb10_account_pill_shows_full_name_at_1920px_and_elides_cleanly_at_800px() {
    let (mut app, ctx) = make_app("Account Pill Canvas");
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;
    let home = coordinates::home(cid);
    app.session.rooms.status.paired = true;
    app.session.rooms.status.profile = Some(photocraft_engine::party::Participant {
        id: photocraft_engine::party::ParticipantId::new(&format!("{:032x}", 1u128)).unwrap(),
        device: photocraft_engine::party::DeviceId::new(&format!("{:032x}", 11u128)).unwrap(),
        display_name: "Hosted acceptance".into(),
    });
    // Add 2 remote peers so Share + peer avatars sit beside the account pill.
    for n in [2u128, 3u128] {
        let pid = id_owner(n);
        app.session.worlds.people.push(Person { profile: pid, display_name: format!("Peer {n}") });
        app.session.worlds.peers.push(Peer {
            profile: pid,
            device: id_device(n),
            camera: home.clone(),
            preview: vec![],
            cursor: None,
            stroke: None,
            expires_at_ms: u64::MAX,
            active_layer: 0,
        });
    }

    fn pill_text_elided(shapes: &[egui::epaint::ClippedShape], pill: Rect) -> Option<(String, bool)> {
        fn visit(shape: &egui::Shape, pill: Rect) -> Option<(String, bool)> {
            match shape {
                egui::Shape::Text(t) if pill.intersects(t.visual_bounding_rect()) => Some((t.galley.text().to_owned(), t.galley.elided)),
                egui::Shape::Vec(v) => v.iter().find_map(|s| visit(s, pill)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, pill))
    }

    // 1. Wide 1920 px header: "Hosted acceptance" renders completely untruncated alongside Share + avatars.
    let out_wide = run_frame_sized(&mut app, &ctx, vec2(1920.0, 900.0), 0.0, vec![]);
    let pill_wide = crate::komaphone_workspace::control_rect(&ctx, "account.pill").expect("account.pill wide");
    let share_wide = crate::komaphone_workspace::control_rect(&ctx, "world.share").expect("world.share wide");
    let peers_wide = crate::komaphone_workspace::control_rect(&ctx, "world.peers").expect("world.peers wide");
    let (wide_txt, wide_elided) = pill_text_elided(&out_wide.shapes, pill_wide).expect("account pill text at 1920 px");
    assert_eq!(wide_txt, "Hosted acceptance");
    assert!(!wide_elided, "1920 px header must render 'Hosted acceptance' without elision");
    assert!(share_wide.right() <= pill_wide.left() + 0.5, "Share must not overlap account pill at 1920 px");
    assert!(peers_wide.right() <= share_wide.left() + 0.5, "Peer avatars must not overlap Share at 1920 px");

    // 2. Narrow 800 px header with a genuinely overflowing account name: elides cleanly with zero overlap.
    app.session.rooms.status.profile.as_mut().unwrap().display_name = "Hosted acceptance very long display name for narrow window".into();
    let out_narrow = run_frame_sized(&mut app, &ctx, vec2(800.0, 720.0), 0.1, vec![]);
    let pill_narrow = crate::komaphone_workspace::control_rect(&ctx, "account.pill").expect("account.pill narrow");
    let share_narrow = crate::komaphone_workspace::control_rect(&ctx, "world.share").expect("world.share narrow");
    let peers_narrow = crate::komaphone_workspace::control_rect(&ctx, "world.peers").expect("world.peers narrow");
    let (narrow_txt, narrow_elided) = pill_text_elided(&out_narrow.shapes, pill_narrow).expect("account pill text at 800 px");
    assert!(narrow_txt.starts_with("Hosted"), "unexpected narrow pill text: {narrow_txt:?}");
    assert!(narrow_elided, "800 px header must pixel-elide overflowing account name (pill_w={:.1})", pill_narrow.width());
    assert!(pill_narrow.width() <= 260.5, "account pill width must respect 260 px cap, got {:.1}", pill_narrow.width());
    assert!(share_narrow.right() <= pill_narrow.left() + 0.5, "Share must not overlap account pill at 800 px: {share_narrow:?} vs {pill_narrow:?}");
    assert!(peers_narrow.right() <= share_narrow.left() + 0.5, "Peer avatars must not overlap Share at 800 px: {peers_narrow:?} vs {share_narrow:?}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ew24_07_alpha_lock_and_erase_on_empty_layer_or_region_skip_commit_without_stranding_draft() {
    let (mut app, ctx, _tmp) = make_sqlite_app("EW24-07-NoOp");
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;
    let account = app.session.worlds.account.clone().unwrap();

    // Pump initial frames until `Presentation` has a prepared `WorldSceneIndex` matching `active.display`.
    let settle_index = |app: &mut PhotocraftApp, t_base: f64| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut t = t_base;
        while std::time::Instant::now() < deadline {
            run_frame(app, &ctx, t, vec![]);
            if let Some(active) = app.session.worlds.active.as_ref()
                && app.world_render.current_index_for(&active.display).is_some()
            {
                return;
            }
            t += 0.02;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("Presentation index did not catch up to active.display within 5s");
    };
    settle_index(&mut app, 0.0);

    let draw = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let view = Viewport { camera: app.session.worlds.active.as_ref().unwrap().viewer.camera.clone(), width: draw.width() as u32, height: draw.height() as u32 };
    let rev_of = |app: &PhotocraftApp| app.session.worlds.active.as_ref().unwrap().display.revision;
    let pending_of = |app: &PhotocraftApp| app.session.worlds.active.as_ref().unwrap().pending;
    let make_draft = |seed: u128, layer: u8, pts: Vec<[f64; 2]>, preserve_alpha: bool, erase: bool| {
        Box::new(Draft {
            account: account.clone(),
            id: StrokeId::new(&format!("{:032x}", seed)).unwrap(),
            layer,
            preserve_alpha,
            stroke: DraftStroke {
                viewport: view.clone(),
                anchor: scene::RegionKey::default(),
                points: pts,
                width: 12.0,
                color: scene::Srgba { rgba: [0.9, 0.1, 0.2, 1.0] },
                erase,
                warning: None,
            },
            brush: None,
            preview_brush: None,
            samples: Vec::new(),
            start_time: 0.0,
            last_screen: [100.0, 100.0],
            last_tick_time: 0.0,
            drawing: false,
            submitted: false,
        })
    };

    // 1. Alpha-Lock stroke AND Erase stroke on completely empty Layer 0:
    //    MUST suppress commit (0 revision bumps, 0 pending), drop draft cleanly (`draft.is_none()`), and stay silent!
    assert_eq!(rev_of(&app), 0);
    app.ui.world.message = None;
    app.ui.world.draft = Some(make_draft(0xE247_0001, 0, vec![[0.0, 0.0], [40.0, 40.0]], true, false));
    input::finish(&mut app);
    assert!(app.ui.world.draft.is_none(), "suppressed Alpha-Lock draft must be dropped cleanly without stranding");
    assert_eq!(rev_of(&app), 0, "Alpha-Lock on empty layer must not bump revision");
    assert_eq!(pending_of(&app), 0);
    assert!(app.ui.world.message.is_none(), "suppressed no-op commit must remain silent");

    app.ui.world.draft = Some(make_draft(0xE247_0002, 0, vec![[0.0, 0.0], [40.0, 40.0]], false, true));
    input::finish(&mut app);
    assert!(app.ui.world.draft.is_none(), "suppressed Erase draft must be dropped cleanly without stranding");
    assert_eq!(rev_of(&app), 0, "Erase on empty layer must not bump revision");
    assert_eq!(pending_of(&app), 0);

    // 2. Alpha-Lock shape patch (`finish_shape_draft`) on empty Layer 0: MUST suppress with 0 revision bumps!
    app.ui.world.shape = WorldShapeOptions { mode: WorldShapeMode::Fill, ..Default::default() };
    let empty_shape = super::shape::ShapeDraft {
        account: account.clone(),
        canvas: cid,
        layer: 0,
        preserve_alpha: true,
        kind: WorldShapeKind::Rectangle,
        viewport: view.clone(),
        start_screen: [20.0, 20.0],
        end_screen: [120.0, 120.0],
        last_pointer_screen: [120.0, 120.0],
        modifiers: Modifiers::NONE,
        reposition: false,
        screen_width: 4.0,
        radius_scale: 1.0,
        color: scene::Srgba { rgba: [0.2, 0.8, 0.3, 1.0] },
        options: app.ui.world.shape,
    };
    input::finish_shape_draft(&mut app, empty_shape, 1.0);
    assert_eq!(rev_of(&app), 0, "Alpha-Lock shape on empty layer must not bump revision");
    assert_eq!(pending_of(&app), 0);

    // 3. Commit a tiny depth-6 sub-pixel stroke at origin on Layer 0, then refresh the prepared index.
    let deep_stroke_id = StrokeId::new(&format!("{:032x}", 0xE247_0003u128)).unwrap();
    let deep_stroke = scene::Stroke {
        id: deep_stroke_id,
        canvas: cid,
        owner: account.profile,
        revision: 0,
        layer: 0,
        anchor: scene::RegionKey { depth: 6, x: scene::Wide(0), y: scene::Wide(0) },
        points: vec![[0.0, 0.0], [10.0, 10.0]],
        width: 4.0,
        color: scene::Srgba { rgba: [0.1, 0.2, 0.9, 1.0] },
        erase: false,
        brush: None,
        samples: None,
        preserve_alpha: false,
    };
    {
        let active = app.session.worlds.active.as_mut().unwrap();
        let mut next = (*active.display).clone();
        next.apply(&scene::shared::AcceptedOp {
            revision: 1,
            op: scene::shared::WorldOp {
                id: scene::shared::OpId::new(&format!("{:032x}", 0xE247_1003u128)).unwrap(),
                canvas: cid,
                author: account.profile,
                device: account.device,
                sequence: 1,
                authority_epoch: 1,
                action: scene::shared::Edit::AddStroke { stroke: deep_stroke },
            },
        })
        .unwrap();
        let arc = Arc::new(next);
        active.canonical = Arc::clone(&arc);
        active.display = arc;
    }
    settle_index(&mut app, 0.5);
    assert_eq!(rev_of(&app), 1);

    // 3a. Alpha-Lock stroke in an empty region far from origin (x = 5000): MUST suppress (0 revision bumps).
    app.ui.world.draft = Some(make_draft(0xE247_0004, 0, vec![[5000.0, 5000.0], [5050.0, 5050.0]], true, false));
    input::finish(&mut app);
    assert!(app.ui.world.draft.is_none(), "suppressed off-region Alpha-Lock draft must not strand");
    assert_eq!(rev_of(&app), 1, "Alpha-Lock on empty region of populated layer must not bump revision");

    // 3b. Alpha-Lock stroke intersecting the tiny depth-6 sub-pixel stroke at origin: MUST NOT suppress!
    app.ui.world.draft = Some(make_draft(0xE247_0005, 0, vec![[-5.0, -5.0], [5.0, 5.0]], true, false));
    input::finish(&mut app);
    assert!(
        app.ui.world.draft.as_ref().is_some_and(|d| d.submitted),
        "Alpha-Lock intersecting sub-pixel depth-6 stroke must submit cleanly (zero false suppression)"
    );
    app.ui.world.draft = None;

    // 4. Remote peer preview on empty Layer 1: Alpha-Lock on Layer 1 MUST NOT suppress!
    let peer_owner = id_owner(77);
    let peer_dev = id_device(77);
    let peer_sid = StrokeId::new(&format!("{:032x}", 0xE247_0077u128)).unwrap();
    app.session.worlds.peers.push(Peer {
        profile: peer_owner,
        device: peer_dev,
        camera: view.camera.clone(),
        preview: vec![[0.0, 0.0], [20.0, 20.0]],
        cursor: None,
        stroke: Some(PreviewStyle {
            id: peer_sid,
            anchor: scene::RegionKey::default(),
            width: 8.0,
            color: scene::Srgba { rgba: [0.0, 0.8, 0.4, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 1,
            preserve_alpha: false,
        }),
        expires_at_ms: u64::MAX,
        active_layer: 1,
    });
    app.ui.world.draft = Some(make_draft(0xE247_0006, 1, vec![[0.0, 0.0], [20.0, 20.0]], true, false));
    input::finish(&mut app);
    assert!(app.ui.world.draft.as_ref().is_some_and(|d| d.submitted), "Alpha-Lock on empty layer with active remote peer preview must NOT suppress");
    app.ui.world.draft = None;
    app.session.worlds.peers.clear();

    // 5. `retained_visual_drafts` targeting empty Layer 2: Alpha-Lock on Layer 2 MUST NOT suppress!
    app.ui.world.retained_visual_drafts.push(RetainedVisualDraft {
        scope_gen: 0,
        draft: make_draft(0xE247_0007, 2, vec![[0.0, 0.0], [20.0, 20.0]], false, false),
        retained_at: web_time::Instant::now(),
    });
    app.ui.world.draft = Some(make_draft(0xE247_0008, 2, vec![[0.0, 0.0], [20.0, 20.0]], true, false));
    input::finish(&mut app);
    assert!(app.ui.world.draft.as_ref().is_some_and(|d| d.submitted), "Alpha-Lock on empty layer with retained_visual_drafts entry must NOT suppress");
    app.ui.world.draft = None;
    app.ui.world.retained_visual_drafts.clear();
}
