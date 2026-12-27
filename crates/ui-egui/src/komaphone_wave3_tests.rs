//! Wave 3 UI/UX acceptance tests for Shared Canvases (`komaphone_world`, `paint_mouse`,
//! `InvitePreview` modal, cursor ring, tether suppression, off-screen collaborator indicators,
//! presets toggle/width, and status/sidebar fixes).

use std::sync::Arc;

use egui::{CursorIcon, Event, Modifiers, PointerButton, Pos2, Rect, Vec2};
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, Srgba, StrokeId, coordinates,
    shared::{DeviceId, OpId, WorldState},
    world_protocol::{CanvasSummary, Member, Peer, Person, PreviewStyle},
};
use photocraft_engine::worlds::{Account, Canvas, InvitePreview, Viewer};

use crate::{PhotocraftApp, Services, komaphone_workspace};

fn owner_id(seed: u8) -> OwnerId {
    OwnerId::new(&format!("{seed:02x}").repeat(16)).unwrap()
}

fn device_id(seed: u8) -> DeviceId {
    DeviceId::new(&format!("{seed:02x}").repeat(16)).unwrap()
}

fn canvas_id(seed: u8) -> CanvasId {
    CanvasId::new(&format!("{seed:02x}").repeat(16)).unwrap()
}

fn world_app() -> PhotocraftApp {
    let me = owner_id(1);
    let my_dev = device_id(2);
    let alice = owner_id(3);
    let alice_dev = device_id(4);
    let cid = canvas_id(10);
    let world = Arc::new(WorldState::new(cid, me, "Studio Canvas".into()).unwrap());
    let home = coordinates::home(cid);
    let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), Services::default());
    app.ui.komaphone.enabled = true;
    app.ui.world.open = true;
    app.session.worlds.account = Some(Account { endpoint: "https://komaphone.example.org".into(), profile: me, device: my_dev });
    let summary = CanvasSummary {
        canvas: cid,
        owner: me,
        name: "Studio Canvas".into(),
        initial_name: "Studio Canvas".into(),
        revision: 4,
        epoch: 1,
        updated_ms: 1_795_063_414_946,
        import_origin: None,
    };
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![Person { profile: me, display_name: "You".into() }, Person { profile: alice, display_name: "Alice".into() }];
    app.session.worlds.people.sort_by_key(|p| p.profile);
    app.session.worlds.members = vec![Member { profile: me, owner: true }, Member { profile: alice, owner: false }];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world),
        display: world,
        pending: 0,
        viewer: Viewer { camera: home, bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    });
    let _ = alice_dev;
    app
}

fn run_frame(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, time: f64, events: Vec<Event>) -> egui::FullOutput {
    let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(time), events, ..Default::default() };
    let mut out = ctx.run_ui(raw, |ui| {
        crate::komaphone_world::show(app, ui);
        crate::paint_mouse::show_picker(app, ui.ctx());
    });
    out.textures_delta.clear();
    out
}

fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn visit(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(list) => {
                for item in list {
                    visit(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        visit(&clipped.shape, &mut out);
    }
    out
}

fn collect_line_segments(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Pos2, Pos2)> {
    fn visit(shape: &egui::Shape, out: &mut Vec<(Pos2, Pos2)>) {
        match shape {
            egui::Shape::LineSegment { points, .. } => out.push((points[0], points[1])),
            egui::Shape::Vec(list) => {
                for item in list {
                    visit(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        visit(&clipped.shape, &mut out);
    }
    out
}

fn wait_for_world_ready(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, time: &mut f64) {
    for _ in 0..200 {
        *time += 0.02;
        run_frame(app, ctx, size, *time, Vec::new());
        if app.world_render.can_render_current {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("world_render did not become ready");
}

#[test]
fn shared_canvas_brush_cursor_ring_and_no_ibeam_leak() {
    let mut app = world_app();
    app.session.tools.brush.size = 40.0;
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 800.0);
    run_frame(&mut app, &ctx, size, 0.1, Vec::new());

    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let hover_pt = draw_rect.center();
    let out = run_frame(&mut app, &ctx, size, 0.2, vec![Event::PointerMoved(hover_pt)]);
    assert_eq!(out.platform_output.cursor_icon, CursorIcon::None, "Brush hover hides OS cursor when ring bitmap is set");
    let img = out.platform_output.cursor_image.as_ref().expect("Shared canvas should set real brush cursor ring bitmap");
    assert!(img.size[0] >= 16 && img.size[1] >= 16, "cursor bitmap should scale to brush ring size: {:?}", img.size);

    // Hovering non-editable labels in the status/toolbar must not produce CursorIcon::Text (IDC_IBEAM).
    let zoom_rect = komaphone_workspace::control_rect(&ctx, "world.zoom").unwrap();
    let zoom_out = run_frame(&mut app, &ctx, size, 0.3, vec![Event::PointerMoved(zoom_rect.center())]);
    assert_ne!(zoom_out.platform_output.cursor_icon, CursorIcon::Text, "Non-editable status labels must never show I-beam cursor");
}

#[test]
fn shared_canvas_smoothing_tether_only_draws_in_pulled_string_mode() {
    let mut app = world_app();
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 800.0);
    let mut time = 0.1;
    wait_for_world_ready(&mut app, &ctx, size, &mut time);
    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();

    // Default Brush uses exponential Smooth 10% (`pulled_string == false`): no detached tether segment!
    app.session.tools.brush.smoothing.enabled = true;
    app.session.tools.brush.smoothing.amount = 0.1;
    app.session.tools.brush.smoothing.pulled_string = false;
    let start = draw_rect.center() - Vec2::new(80.0, 0.0);
    let mid = draw_rect.center();
    time += 0.05;
    run_frame(
        &mut app,
        &ctx,
        size,
        time,
        vec![Event::PointerMoved(start), Event::PointerButton { pos: start, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    time += 0.05;
    let exp_out = run_frame(&mut app, &ctx, size, time, vec![Event::PointerMoved(mid)]);
    // Exclude edge-anchored floating HUD pills (`Order::Middle` dividers/chevrons) so we measure only canvas tether lines.
    let inner_draw_rect = draw_rect.shrink2(Vec2::new(48.0, 72.0));
    let exp_lines = collect_line_segments(&exp_out.shapes).into_iter().filter(|(a, b)| inner_draw_rect.contains(*a) && inner_draw_rect.contains(*b)).count();
    // Release pointer cleanly
    time += 0.05;
    run_frame(&mut app, &ctx, size, time, vec![Event::PointerButton { pos: mid, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);
    assert_eq!(exp_lines, 0, "Smooth 10% (exponential) must not draw pulled-string tether segment");

    // Reset draft state cleanly for the second stroke check on a fresh world_app().
    let mut app2 = world_app();
    let ctx2 = egui::Context::default();
    let mut time2 = 0.1;
    wait_for_world_ready(&mut app2, &ctx2, size, &mut time2);
    let draw_rect2 = komaphone_workspace::control_rect(&ctx2, "world.drawing").unwrap();

    // Pulled-string mode (`pulled_string == true`) draws the tether string!
    app2.session.tools.brush.smoothing.enabled = true;
    app2.session.tools.brush.smoothing.pulled_string = true;
    app2.session.tools.brush.smoothing.amount = 0.85;
    let start2 = draw_rect2.center() - Vec2::new(40.0, 40.0);
    let far2 = draw_rect2.center() + Vec2::new(120.0, 60.0);
    time2 += 0.05;
    run_frame(
        &mut app2,
        &ctx2,
        size,
        time2,
        vec![Event::PointerMoved(start2), Event::PointerButton { pos: start2, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    time2 += 0.05;
    let pulled_out = run_frame(&mut app2, &ctx2, size, time2, vec![Event::PointerMoved(far2)]);
    let inner_draw_rect2 = draw_rect2.shrink2(Vec2::new(48.0, 72.0));
    let pulled_lines =
        collect_line_segments(&pulled_out.shapes).into_iter().filter(|(a, b)| inner_draw_rect2.contains(*a) && inner_draw_rect2.contains(*b)).count();
    assert!(pulled_lines >= 1, "Pulled-string smoothing mode should draw the tether line");
}

#[test]
fn shared_canvas_status_copy_pluralization_and_error_clearing() {
    let mut app = world_app();
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, app.ui.theme);
    let size = Vec2::new(1280.0, 800.0);

    // 1 edit vs 2 edits pluralization (compact pill in header; full honest status inside Sync & durability popover).
    app.session.worlds.active.as_mut().unwrap().pending = 1;
    let out1 = run_frame(&mut app, &ctx, size, 0.05, Vec::new());
    let t1_pill = collect_texts(&out1.shapes).join("\n");
    assert!(t1_pill.contains("1 waiting"), "compact sync pill for 1 edit: {t1_pill}");
    let sync_pos = komaphone_workspace::control_rect(&ctx, "world.syncPill").expect("world.syncPill").center();
    run_frame(
        &mut app,
        &ctx,
        size,
        0.08,
        vec![Event::PointerMoved(sync_pos), Event::PointerButton { pos: sync_pos, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    run_frame(
        &mut app,
        &ctx,
        size,
        0.10,
        vec![Event::PointerButton { pos: sync_pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }],
    );
    let pop1 = run_frame(&mut app, &ctx, size, 0.12, Vec::new());
    let t1 = collect_texts(&pop1.shapes).join("\n");
    assert!(t1.contains("1 edit waiting to sync") && !t1.contains("1 edits"), "singular pluralization: {t1}");

    app.session.worlds.active.as_mut().unwrap().pending = 2;
    let out2 = run_frame(&mut app, &ctx, size, 0.2, Vec::new());
    let t2 = collect_texts(&out2.shapes).join("\n");
    assert!(t2.contains("2 waiting"), "compact sync pill for 2 edits: {t2}");
    assert!(t2.contains("2 edits waiting to sync"), "pluralization for 2 edits: {t2}");

    // Dismiss the open Sync popover before starting a brush stroke (`EW23-07`: first press on canvas while a popup is open closes it without drawing).
    egui::Popup::close_all(&ctx);
    run_frame(&mut app, &ctx, size, 0.25, Vec::new());

    // Active drag shows compact "Saving..." pill (and never flashes unsaved warning); opening sync popover shows "Drawing · stroke in progress".
    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let pt = draw_rect.center();
    run_frame(
        &mut app,
        &ctx,
        size,
        0.3,
        vec![Event::PointerMoved(pt), Event::PointerButton { pos: pt, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    let drag_out = run_frame(&mut app, &ctx, size, 0.32, vec![Event::PointerMoved(pt + Vec2::new(12.0, 4.0))]);
    let drag_text = collect_texts(&drag_out.shapes).join("\n");
    assert!(drag_text.contains("Saving..."), "active stroke pill copy: {drag_text}");
    assert!(!drag_text.contains("Current stroke has not been saved"), "must not flash unsaved warning during drag");
    run_frame(&mut app, &ctx, size, 0.35, vec![Event::PointerButton { pos: pt, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }]);

    // Deduplicate worlds.error (status in Sync popover already shows worlds.error, toast/error row must not repeat it).
    *app.ui.world = Default::default();
    app.ui.world.open = true;
    app.session.worlds.error = Some("Sync timed out".into());
    app.ui.world.message = None;
    let sync_pos2 = komaphone_workspace::control_rect(&ctx, "world.syncPill").expect("world.syncPill").center();
    run_frame(
        &mut app,
        &ctx,
        size,
        0.37,
        vec![
            Event::PointerMoved(sync_pos2),
            Event::PointerButton { pos: sync_pos2, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
        ],
    );
    run_frame(
        &mut app,
        &ctx,
        size,
        0.39,
        vec![Event::PointerButton { pos: sync_pos2, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }],
    );
    let err_out = run_frame(&mut app, &ctx, size, 0.42, Vec::new());
    let err_texts = collect_texts(&err_out.shapes);
    let err_occurrences = err_texts.iter().filter(|s| s.as_str() == "Sync timed out").count();
    assert_eq!(err_occurrences, 1, "worlds.error should appear once (not duplicated across popover and toast): {err_texts:?}");
}

#[test]
fn shared_canvas_presets_toggle_width_and_alt_tab_close() {
    let mut app = world_app();
    // In Option B, `world.brush.presets` lives in Studio Mode's floating top-center pill.
    app.ui.komaphone.studio_mode = true;
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, app.ui.theme);
    let size = Vec2::new(1280.0, 800.0);
    run_frame(&mut app, &ctx, size, 0.05, Vec::new());
    run_frame(&mut app, &ctx, size, 0.1, Vec::new());

    // Measure Presets button rect on Brush vs Pencil (reserved Hard width prevents shift).
    let brush_presets_rect = komaphone_workspace::control_rect(&ctx, "world.brush.presets").unwrap();
    let pencil_rect = komaphone_workspace::control_rect(&ctx, "world.tool.pencil").unwrap();
    run_frame(
        &mut app,
        &ctx,
        size,
        0.2,
        vec![
            Event::PointerMoved(pencil_rect.center()),
            Event::PointerButton { pos: pencil_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: pencil_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    run_frame(&mut app, &ctx, size, 0.25, Vec::new());
    let pencil_presets_rect = komaphone_workspace::control_rect(&ctx, "world.brush.presets").unwrap();
    assert!(
        (brush_presets_rect.min.x - pencil_presets_rect.min.x).abs() < 1.5,
        "Presets button must not shift when Hard is hidden for Pencil: brush={brush_presets_rect:?}, pencil={pencil_presets_rect:?}"
    );

    // Click Presets to open popup, then re-click Presets to toggle it closed.
    run_frame(
        &mut app,
        &ctx,
        size,
        0.3,
        vec![
            Event::PointerMoved(pencil_presets_rect.center()),
            Event::PointerButton { pos: pencil_presets_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: pencil_presets_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.ui.brush_picker.is_some(), "clicking Presets opens preset picker");

    run_frame(
        &mut app,
        &ctx,
        size,
        0.4,
        vec![
            Event::PointerMoved(pencil_presets_rect.center()),
            Event::PointerButton { pos: pencil_presets_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: pencil_presets_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.ui.brush_picker.is_none(), "re-clicking Presets button toggles picker closed");

    // Open again, then simulate Alt-Tab (WindowFocused(false)): must close cleanly.
    run_frame(
        &mut app,
        &ctx,
        size,
        0.5,
        vec![
            Event::PointerMoved(pencil_presets_rect.center()),
            Event::PointerButton { pos: pencil_presets_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: pencil_presets_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.ui.brush_picker.is_some());
    run_frame(&mut app, &ctx, size, 0.6, vec![Event::WindowFocused(false)]);
    assert!(app.ui.brush_picker.is_none(), "WindowFocused(false) (Alt-Tab) closes Presets popup");

    // Verify picking a preset updates active cue AND refreshes world_locked_width when lock_width is true.
    app.ui.world.tools.lock_width = true;
    run_frame(&mut app, &ctx, size, 0.7, Vec::new());
    let before_locked = app.ui.world.world_locked_width;
    let target_preset = app
        .session
        .tools
        .presets
        .iter()
        .find(|p| (p.brush.size - app.session.tools.brush.size).abs() > 1.0)
        .map(|p| p.name.clone())
        .expect("preset with distinct brush size");
    app.run("tools.setBrush", serde_json::json!({"preset": target_preset})).unwrap();
    // Option B shows the active preset name directly inside the compact dropdown pill (without the old "Preset: " prefix).
    let out_preset = run_frame(&mut app, &ctx, size, 0.8, Vec::new());
    let texts_preset = collect_texts(&out_preset.shapes);
    assert!(texts_preset.iter().any(|t| t.contains(&target_preset)), "Presets button shows active preset `{target_preset}`: {texts_preset:?}");
    assert_ne!(app.ui.world.world_locked_width, before_locked, "world_locked_width refreshes when preset changes brush.size");
}

#[test]
fn shared_canvas_clamped_peer_badge_and_offscreen_jump() {
    let mut app = world_app();
    let alice = owner_id(3);
    let alice_dev = device_id(4);
    let cid = app.session.worlds.active.as_ref().unwrap().info.canvas;
    let home = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    let center = coordinates::center(&home).unwrap();
    let local = coordinates::local_at(&home.region, center).unwrap();
    let near_top = coordinates::point(&home.region, [local[0], local[1] - 450.0]).unwrap();
    let offscreen_cursor = coordinates::point(&home.region, [local[0] + 2500.0, local[1]]).unwrap();
    let peer_cam = coordinates::target(cid, offscreen_cursor, 0, 1.0).unwrap();

    // 1. Near-top cursor clamps label inside canvas bounds (>= rect.top() + 4).
    app.session.worlds.peers = vec![Peer {
        profile: alice,
        device: alice_dev,
        camera: home.clone(),
        preview: vec![],
        cursor: Some(near_top),
        stroke: Some(PreviewStyle {
            id: StrokeId::new(&"aa".repeat(16)).unwrap(),
            anchor: home.region,
            width: 8.0,
            color: Srgba { rgba: [0.85, 0.15, 0.2, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        }),
        expires_at_ms: u64::MAX,
        active_layer: 0,
    }];
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 800.0);
    let top_out = run_frame(&mut app, &ctx, size, 0.1, Vec::new());
    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let label_rects: Vec<Rect> = top_out
        .shapes
        .iter()
        .filter_map(|c| match &c.shape {
            egui::Shape::Text(t) if t.galley.text() == "Alice" => Some(c.clip_rect),
            _ => None,
        })
        .collect();
    assert!(!label_rects.is_empty(), "peer badge for Alice should render");
    for clip in label_rects {
        assert!(clip.top() >= draw_rect.top(), "badge must stay within canvas top bound: clip={clip:?}, draw={draw_rect:?}");
    }

    // 2. Move peer cursor off-screen: renders clickable edge indicator pill; clicking it starts Flight to peer_cam.
    app.session.worlds.peers[0].cursor = Some(offscreen_cursor);
    app.session.worlds.peers[0].camera = peer_cam.clone();
    run_frame(&mut app, &ctx, size, 0.2, Vec::new());
    let pill_id = format!("world.peer.indicator.{}", alice_dev.as_str());
    let pill_rect = komaphone_workspace::control_rect(&ctx, &pill_id).expect("off-screen peer directional indicator pill");
    assert!(draw_rect.intersects(pill_rect), "indicator pill sits on canvas edge: {pill_rect:?}");

    run_frame(
        &mut app,
        &ctx,
        size,
        0.3,
        vec![
            Event::PointerMoved(pill_rect.center()),
            Event::PointerButton { pos: pill_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: pill_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.session.worlds.flight.is_some(), "clicking off-screen peer indicator triggers animated Flight to Peer.camera");
}

#[test]
fn shared_canvas_collapsed_header_bookmarks_owner_and_create_name_reset() {
    let mut app = world_app();
    let home = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    // 128 bookmarks + sidebar collapsed shows active canvas name in top header.
    app.session.worlds.active.as_mut().unwrap().viewer.bookmarks = (0..128).map(|i| Bookmark { name: format!("Stop {i:03}"), camera: home.clone() }).collect();
    app.ui.world.sidebar_collapsed = true;
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 800.0);
    let collapsed_out = run_frame(&mut app, &ctx, size, 0.1, Vec::new());
    assert!(collect_texts(&collapsed_out.shapes).iter().any(|t| t == "Studio Canvas"), "collapsed header must display active canvas name");

    // Pending create canvas name clears once server confirms canvas in items.
    let created = canvas_id(99);
    app.ui.world.name = "Brand New World".into();
    app.ui.world.pending_create_canvas = Some(created);
    run_frame(&mut app, &ctx, size, 0.2, Vec::new());
    assert_eq!(app.ui.world.name, "Brand New World", "draft create name stays until confirmed");
    app.session.worlds.items.push(CanvasSummary {
        canvas: created,
        owner: owner_id(1),
        name: "Brand New World".into(),
        initial_name: "Brand New World".into(),
        revision: 0,
        epoch: 1,
        updated_ms: 0,
        import_origin: None,
    });
    run_frame(&mut app, &ctx, size, 0.3, Vec::new());
    assert!(app.ui.world.name.is_empty(), "New canvas name clears once canvas creation is confirmed");
}

#[test]
fn shared_canvas_invite_preview_modal_renders_and_cancels_cleanly() {
    let mut app = world_app();
    app.session.worlds.invite_preview = Some(InvitePreview {
        canvas: canvas_id(77),
        invite: OpId::new(&"cc".repeat(16)).unwrap(),
        name: "Weekend Sketchbook".into(),
        owner_label: "Alice".into(),
        member_count: 3,
        expires_at_ms: 1_800_000_000_000,
        code_or_token: "ABCD-EFGH".into(),
        endpoint: Some("https://komaphone.example.org".into()),
    });
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 800.0);
    run_frame(&mut app, &ctx, size, 0.1, Vec::new());
    let out = run_frame(&mut app, &ctx, size, 0.15, Vec::new());
    let texts = collect_texts(&out.shapes).join("\n");
    assert!(texts.contains("Join shared canvas"), "modal heading missing: {texts}");
    assert!(texts.contains("Weekend Sketchbook"), "canvas name missing: {texts}");
    assert!(texts.contains("Alice"), "owner label missing: {texts}");
    assert!(texts.contains("3 members"), "member count missing: {texts}");
    assert!(komaphone_workspace::control_rect(&ctx, "world.invitePreview.join").is_some(), "Join button missing");
    let cancel_rect = komaphone_workspace::control_rect(&ctx, "world.invitePreview.cancel").expect("Cancel button missing");

    run_frame(
        &mut app,
        &ctx,
        size,
        0.2,
        vec![
            Event::PointerMoved(cancel_rect.center()),
            Event::PointerButton { pos: cancel_rect.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: cancel_rect.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.session.worlds.invite_preview.is_none(), "clicking Cancel clears invite_preview");
}

#[test]
fn shared_canvas_owner_role_short_code_and_undo_redo_buttons() {
    let mut app = world_app();
    app.session.worlds.invitation = Some(serde_json::json!({
        "canvas": "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
        "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "secret": "secret-val",
        "short_code": "abcdefgh"
    }));
    let ctx = egui::Context::default();
    PhotocraftApp::setup_context(&ctx, app.ui.theme);
    let size = Vec2::new(1280.0, 1200.0);
    run_frame(&mut app, &ctx, size, 0.05, Vec::new());
    // In Option B, invitations and members live inside the Share & Members modal (`world.share`).
    let share_pos = komaphone_workspace::control_rect(&ctx, "world.share").expect("world.share button").center();
    run_frame(
        &mut app,
        &ctx,
        size,
        0.1,
        vec![
            Event::PointerMoved(share_pos),
            Event::PointerButton { pos: share_pos, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
        ],
    );
    run_frame(
        &mut app,
        &ctx,
        size,
        0.15,
        vec![Event::PointerButton { pos: share_pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE }],
    );
    assert!(app.ui.world.share_modal_open, "Share modal should open");
    let first = run_frame(&mut app, &ctx, size, 0.2, Vec::new());
    let out = if let Some(header_pos) = first.shapes.iter().find_map(|c| match &c.shape {
        egui::Shape::Text(t) if t.galley.text() == "People and invitations" => Some(t.pos + Vec2::new(20.0, 6.0)),
        _ => None,
    }) {
        run_frame(
            &mut app,
            &ctx,
            size,
            0.22,
            vec![
                Event::PointerMoved(header_pos),
                Event::PointerButton { pos: header_pos, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
                Event::PointerButton { pos: header_pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
            ],
        );
        run_frame(&mut app, &ctx, size, 0.25, Vec::new())
    } else {
        first
    };
    let texts = collect_texts(&out.shapes);
    assert!(texts.iter().any(|t| t == "· owner"), "owner role badge must not be truncated: {texts:?}");
    assert!(texts.iter().any(|t| t == "ABCD-EFGH"), "formatted short invite code should render: {texts:?}");
    assert!(komaphone_workspace::control_rect(&ctx, "world.invitation.copyCode").is_some(), "Copy code button should exist");
    assert!(komaphone_workspace::control_rect(&ctx, "world.invitation.copyLink").is_some(), "Copy link button should exist");
    assert!(komaphone_workspace::control_rect(&ctx, "komaphone.world.undo").is_some(), "Undo mine button should exist");
    assert!(komaphone_workspace::control_rect(&ctx, "komaphone.world.redo").is_some(), "Redo mine button should exist");
}

#[cfg(not(target_arch = "wasm32"))]
mod wgpu_visuals {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Duration;

    use photocraft_engine::Session;
    use photocraft_engine::paint::{BrushSettings, presets};
    use photocraft_engine::scene::{
        RegionKey, Stroke,
        shared::{AcceptedOp, Edit, WorldOp},
    };
    use photocraft_engine::world_brush::to_stroke_brush;
    use photocraft_room_client::world_worker::WorldAccess;

    use crate::Tool;

    #[derive(Default)]
    struct Credentials(Mutex<BTreeMap<(String, String), String>>);

    impl photocraft_room_client::CredentialStore for Credentials {
        fn get(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(&(namespace.into(), key.into())).cloned())
        }
        fn set(&self, namespace: &str, key: &str, secret: &str) -> photocraft_room_client::Result<()> {
            self.0.lock().unwrap().insert((namespace.into(), key.into()), secret.into());
            Ok(())
        }
        fn remove(&self, namespace: &str, key: &str) -> photocraft_room_client::Result<()> {
            self.0.lock().unwrap().remove(&(namespace.into(), key.into()));
            Ok(())
        }
    }

    fn evidence_renders_dir() -> Option<PathBuf> {
        let dir = std::env::var_os("KOMAPHONE_WAVE3_EVIDENCE_DIR").map(PathBuf::from)?;
        let renders = dir.join("renders");
        std::fs::create_dir_all(&renders).unwrap();
        Some(renders)
    }

    fn make_stroke(canvas: CanvasId, seed: u128, owner: OwnerId, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
        let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round preset").brush;
        brush.size = size;
        brush.hardness = 0.9;
        brush.opacity = color[3];
        brush.color = color;
        brush.seed = 400 + seed as u64;
        let sb = to_stroke_brush(&brush, 1.0, false).unwrap();
        Stroke {
            id: StrokeId::new(&format!("{seed:032x}")).unwrap(),
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: pts,
            width: f64::from(size),
            color: Srgba { rgba: color },
            erase: false,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
            preserve_alpha: false,
        }
    }

    #[test]
    fn wave3_headless_wgpu_visual_captures_1x_and_2x() {
        let _lock = photocraft_testkit::gpu_lock();
        let renders_dir = evidence_renders_dir();

        for (density, tag) in [(1.0f32, "1x"), (2.0f32, "2x")] {
            let tmp = tempfile::tempdir().unwrap();
            let mut room = photocraft_room_client::Outbox::open(tmp.path().join("room.sqlite"), Box::<Credentials>::default()).unwrap();
            room.configure("https://komaphone.example.org", "Wave3 Tester").unwrap();
            let pair = room.next().unwrap().unwrap();
            room.acknowledge(&pair, &photocraft_engine::party::protocol::RpcResponse::Paired { participant: room.status().profile.unwrap() }).unwrap();
            let access = WorldAccess::from_room(&room).unwrap().unwrap();
            let me = access.scope().profile;
            let my_dev = access.scope().device;
            let alice = owner_id(3);
            let alice_dev = device_id(4);
            let bob = owner_id(5);
            let bob_dev = device_id(6);
            let cid = canvas_id(10);
            let older_cid = canvas_id(11);

            let mut world = WorldState::new(cid, me, "Studio Canvas".into()).unwrap();
            let s1 = make_stroke(cid, 0x101, me, vec![[-120.0, -40.0], [120.0, 40.0]], 26.0, [0.14, 0.44, 0.90, 1.0]);
            let s2 = make_stroke(cid, 0x102, alice, vec![[-80.0, 90.0], [90.0, -80.0]], 22.0, [0.88, 0.22, 0.30, 0.85]);
            for (idx, (author, dev, stroke)) in [(me, my_dev, s1), (alice, alice_dev, s2)].into_iter().enumerate() {
                let rev = world.revision + 1;
                let seq = world.next_sequence(dev).unwrap();
                world
                    .apply(&AcceptedOp {
                        revision: rev,
                        op: WorldOp {
                            id: OpId::new(&format!("{:032x}", 0x200 + idx)).unwrap(),
                            canvas: cid,
                            author,
                            device: dev,
                            sequence: seq,
                            authority_epoch: 1,
                            action: Edit::AddStroke { stroke },
                        },
                    })
                    .unwrap();
            }
            let world_arc = Arc::new(world);
            let home = coordinates::home(cid);
            let center = coordinates::center(&home).unwrap();
            let local = coordinates::local_at(&home.region, center).unwrap();
            let near_top = coordinates::point(&home.region, [local[0] - 40.0, local[1] - 420.0]).unwrap();
            let offscreen_pt = coordinates::point(&home.region, [local[0] + 2400.0, local[1] + 120.0]).unwrap();
            let bob_cam = coordinates::target(cid, offscreen_pt, 0, 1.0).unwrap();

            let summary_recent = CanvasSummary {
                canvas: cid,
                owner: me,
                name: "Studio Canvas".into(),
                initial_name: "Studio Canvas".into(),
                revision: world_arc.revision,
                epoch: 1,
                updated_ms: 1_795_100_000_000,
                import_origin: None,
            };
            let summary_older = CanvasSummary {
                canvas: older_cid,
                owner: alice,
                name: "Alpha Older Sketch".into(),
                initial_name: "Alpha Older Sketch".into(),
                revision: 7,
                epoch: 1,
                updated_ms: 1_795_000_000_000,
                import_origin: None,
            };

            let worlds_path = tmp.path().join("worlds.sqlite");
            let bookmarks: Vec<Bookmark> = (0..128).map(|i| Bookmark { name: format!("Stop {i:03}"), camera: home.clone() }).collect();

            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1280.0, 720.0))
                .with_pixels_per_point(density)
                .with_max_steps(32)
                .wgpu()
                .wgpu_setup(eframe::egui_wgpu::WgpuSetup::without_display_handle())
                .build_eframe(move |cc| {
                    PhotocraftApp::setup_context(&cc.egui_ctx, crate::theme::ThemeKind::Studio);
                    let mut session = Session::new();
                    session.enable_worlds(worlds_path.clone(), Default::default()).unwrap();
                    session.thumbnail_access(Some(&access));
                    session.worlds.account = Some(Account { endpoint: "https://komaphone.example.org".into(), profile: me, device: my_dev });
                    // Insert older first, then call `sort_canvases()` to verify recent-activity sorting.
                    session.worlds.items = vec![summary_older.clone(), summary_recent.clone()];
                    session.worlds.sort_canvases();
                    session.thumbnail_catalog_changed();
                    let mut people = vec![
                        Person { profile: me, display_name: "You".into() },
                        Person { profile: alice, display_name: "Alice".into() },
                        Person { profile: bob, display_name: "Bob".into() },
                    ];
                    people.sort_by_key(|p| p.profile);
                    session.worlds.people = people;
                    session.worlds.members =
                        vec![Member { profile: me, owner: true }, Member { profile: alice, owner: false }, Member { profile: bob, owner: false }];
                    session.worlds.invitation = Some(serde_json::json!({
                        "canvas": cid.as_str(),
                        "id": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "secret": "secret-val",
                        "short_code": "abcdefgh"
                    }));
                    session.worlds.peers = vec![
                        Peer {
                            profile: alice,
                            device: alice_dev,
                            camera: home.clone(),
                            preview: vec![],
                            cursor: Some(near_top),
                            stroke: None,
                            expires_at_ms: u64::MAX,
                            active_layer: 0,
                        },
                        Peer {
                            profile: bob,
                            device: bob_dev,
                            camera: bob_cam.clone(),
                            preview: vec![],
                            cursor: Some(offscreen_pt),
                            stroke: None,
                            expires_at_ms: u64::MAX,
                            active_layer: 0,
                        },
                    ];
                    session.worlds.active = Some(Canvas {
                        info: summary_recent,
                        canonical: Arc::clone(&world_arc),
                        display: Arc::clone(&world_arc),
                        pending: 0,
                        viewer: Viewer { camera: home, bookmarks, review: None, active_layer: 0, hidden_layers: 0 },
                        notice: None,
                    });
                    session.tools.foreground = [0.16, 0.44, 0.92, 1.0];
                    session.tools.brush.size = 44.0;
                    session.tools.brush.smoothing.enabled = true;
                    session.tools.brush.smoothing.amount = 0.10;
                    session.tools.brush.smoothing.pulled_string = false;

                    let mut app = PhotocraftApp::new(session, Services::default());
                    app.ui.komaphone.enabled = true;
                    app.ui.komaphone.studio_mode = true;
                    app.ui.world.open = true;
                    app.ui.tool = Tool::Brush;
                    if let Some(state) = cc.wgpu_render_state.as_ref() {
                        app.set_wgpu(state.clone());
                    }
                    app
                });

            let mut ready = false;
            let mut has_thumb = false;
            let mut canvas_ready = false;
            for _ in 0..120 {
                harness.run_steps(2);
                has_thumb = harness.state_mut().session.world_thumbnail(cid).unwrap().is_some();
                canvas_ready = harness.state().world_render.rendered_revision.is_some();
                if has_thumb && canvas_ready {
                    ready = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(ready, "{tag}: shared canvas & sidebar thumbnail failed to render (has_thumb={has_thumb}, canvas_ready={canvas_ready})");
            harness.run_steps(4);

            // Verify recent-activity sort puts Studio Canvas ahead of Alpha Older Sketch.
            assert_eq!(harness.state().session.worlds.items[0].canvas, cid);
            assert!(harness.state().session.is_enabled("komaphone.world.undo"), "{tag}: Undo mine should be enabled");

            // Expand "Bookmarks" section in sidebar to verify bounded ScrollArea.
            if let Some(bm_hdr) = komaphone_workspace::control_rect(&harness.ctx, "world.section.bookmarks") {
                harness.hover_at(bm_hdr.center());
                harness.event(Event::PointerButton { pos: bm_hdr.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
                harness.event(Event::PointerButton { pos: bm_hdr.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
                harness.run_steps(4);
            }

            // Scene 01: Active stroke drag ("Drawing · stroke in progress"), brush cursor ring,
            // clamped Alice badge, off-screen Bob pill, non-blank thumbnail.
            harness.state_mut().ui.world.message = None;
            harness.state_mut().session.worlds.error = None;
            let draw_rect = komaphone_workspace::control_rect(&harness.ctx, "world.drawing").unwrap();
            let start = draw_rect.center() - Vec2::new(60.0, 20.0);
            let drag_pt = draw_rect.center() + Vec2::new(40.0, 30.0);
            harness.hover_at(start);
            harness.step();
            harness.event(Event::PointerButton { pos: start, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
            harness.step();
            harness.event(Event::PointerMoved(drag_pt));
            harness.step();

            let cursor_img = harness.output().platform_output.cursor_image.as_ref().expect("shared canvas should set real brush cursor ring bitmap");
            assert!(usize::from(cursor_img.size[0]) >= (16.0 * density) as usize, "{tag}: cursor bitmap size={:?}", cursor_img.size);
            assert_ne!(harness.output().platform_output.cursor_icon, CursorIcon::Text, "{tag}: must not leak IDC_IBEAM");
            let pill_rect = komaphone_workspace::control_rect(&harness.ctx, &format!("world.peer.indicator.{}", bob_dev.as_str()))
                .expect("off-screen Bob indicator missing");
            assert!(draw_rect.intersects(pill_rect));

            let shot1 = harness.render().unwrap();
            assert_eq!(shot1.width(), (1280.0 * density) as u32);
            assert_eq!(shot1.height(), (720.0 * density) as u32);
            if let Some(dir) = &renders_dir {
                shot1.save(dir.join(format!("01-cursor-ring-active-stroke-peer-badges-{tag}.png"))).unwrap();
            }

            // Release pointer cleanly and clear offline worker message.
            harness.event(Event::PointerButton { pos: drag_pt, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
            harness.run_steps(4);
            harness.state_mut().ui.world.message = None;
            harness.state_mut().session.worlds.error = None;

            // Scene 02: Brush Settings (Scattering selected, no dead Brushes row) + Bookmarks ScrollArea scrolled into view.
            harness.state_mut().ui.panels.brush_settings = true;
            harness.state_mut().ui.brush_section = 2; // Scattering
            if let Some(bm_hdr) = komaphone_workspace::control_rect(&harness.ctx, "world.section.bookmarks") {
                harness.hover_at(bm_hdr.center());
                harness.event(Event::MouseWheel {
                    source: egui::MouseWheelSource::Unknown,
                    unit: egui::MouseWheelUnit::Point,
                    delta: Vec2::new(0.0, -320.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: Modifiers::NONE,
                });
                harness.run_steps(3);
            }
            harness.state_mut().ui.world.message = None;
            harness.state_mut().session.worlds.error = None;
            harness.run_steps(3);
            let shot2 = harness.render().unwrap();
            if let Some(dir) = &renders_dir {
                shot2.save(dir.join(format!("02-brush-settings-bookmarks-scroll-{tag}.png"))).unwrap();
            }

            // Scene 03: Presets popup (unobstructed) + "Saved locally · 1 edit waiting to sync".
            harness.state_mut().ui.panels.brush_settings = false;
            harness.state_mut().session.worlds.active.as_mut().unwrap().pending = 1;
            harness.state_mut().ui.world.message = None;
            harness.state_mut().session.worlds.error = None;
            harness.run_steps(2);
            let presets_rect = komaphone_workspace::control_rect(&harness.ctx, "world.brush.presets").unwrap();
            let ctx_clone = harness.ctx.clone();
            crate::brush_picker::open(&mut harness.state_mut().ui, &ctx_clone, [presets_rect.left(), presets_rect.bottom()]);
            harness.run_steps(4);
            let shot3 = harness.render().unwrap();
            if let Some(dir) = &renders_dir {
                shot3.save(dir.join(format!("03-presets-popup-and-1-edit-status-{tag}.png"))).unwrap();
            }

            // Scene 04: Collapsed sidebar showing active canvas name + stranded draft ("Current stroke has not been saved").
            harness.state_mut().ui.brush_picker = None;
            harness.state_mut().ui.world.sidebar_collapsed = true;
            harness.run_steps(3);
            assert!(komaphone_workspace::control_rect(&harness.ctx, "world.activeName").is_some(), "{tag}: collapsed active canvas name missing");
            let draw_rect4 = komaphone_workspace::control_rect(&harness.ctx, "world.drawing").unwrap();
            let s4 = draw_rect4.center();
            harness.hover_at(s4);
            harness.step();
            harness.event(Event::PointerButton { pos: s4, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
            harness.step();
            harness.event(Event::PointerMoved(s4 + Vec2::new(24.0, 12.0)));
            harness.step();
            harness.state_mut().ui.world.cancel_gesture_for_switch();
            harness.state_mut().ui.world.message = None;
            harness.state_mut().session.worlds.error = None;
            harness.run_steps(3);
            assert!(harness.state().ui.world.has_stranded_draft(), "{tag}: stranded draft expected");
            let shot4 = harness.render().unwrap();
            if let Some(dir) = &renders_dir {
                shot4.save(dir.join(format!("04-collapsed-header-stranded-draft-{tag}.png"))).unwrap();
            }

            // Scene 05: Fresh idle state with Join Canvas Preview modal (`komaphone://join/...`), active Join button, and clean status.
            *harness.state_mut().ui.world = Default::default();
            harness.state_mut().ui.world.open = true;
            harness.state_mut().ui.world.pending_invite_endpoint = Some("https://komaphone.example.org".into());
            harness.state_mut().session.worlds.error = None;
            harness.state_mut().session.worlds.invite_preview = Some(InvitePreview {
                canvas: canvas_id(77),
                invite: OpId::new(&"cc".repeat(16)).unwrap(),
                name: "Weekend Sketchbook".into(),
                owner_label: "Alice".into(),
                member_count: 3,
                expires_at_ms: 1_800_000_000_000,
                code_or_token: "ABCD-EFGH".into(),
                endpoint: Some("https://komaphone.example.org".into()),
            });
            harness.run_steps(4);
            assert!(komaphone_workspace::control_rect(&harness.ctx, "world.invitePreview.join").is_some());
            assert!(komaphone_workspace::control_rect(&harness.ctx, "world.invitePreview.cancel").is_some());
            let shot5 = harness.render().unwrap();
            if let Some(dir) = &renders_dir {
                shot5.save(dir.join(format!("05-invite-preview-modal-{tag}.png"))).unwrap();
            }
        }
    }
}
