//! SMOOTH-01 integration tests & offscreen wgpu screenshot capture:
//! Exposes Brush Smoothing (`0-100%` + pulled-string options popover) directly on the
//! Infinite Canvas (Shared & Local) floating brush pill, verifies `PresetOverride`
//! (`TBF-03-SKIP`) preservation & reset, and guards `1280x720` zero-overlap layout invariants.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape, Vec2, pos2, vec2};
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Person},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer, WorldMode};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_presets;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::theme::ThemeKind;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type SmoothHarness = egui_kittest::Harness<'static, PhotocraftApp>;

const SMOOTHING_POPUP_IDS: [&str; 5] = [
    "world.brush.smoothing.slider",
    "world.brush.smoothing.pulledString",
    "world.brush.smoothing.catchUp",
    "world.brush.smoothing.catchUpOnEnd",
    "world.brush.smoothing.adjustForZoom",
];

fn offline_update_stub() -> photocraft_engine::updates_cmds::CheckFn {
    Box::new(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(Ok(None));
        Ok(rx)
    })
}

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}

fn build_harness(size: Vec2, theme: ThemeKind, wgpu: bool, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> SmoothHarness {
    let mut builder = egui_kittest::Harness::builder().with_size(size).with_pixels_per_point(1.0).with_step_dt(1.0 / 60.0).with_max_steps(64);
    if wgpu {
        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        builder = builder.with_render_options(render_options).wgpu();
    }
    let mut harness = builder.build_eframe(move |cc| {
        let services = Services { check_updates: Some(offline_update_stub()), ..Services::default() };
        let mut app = PhotocraftApp::new(Session::new(), services);
        app.ui.komaphone.enabled = true;
        app.ui.komaphone.home_open = false;
        app.ui.komaphone.studio_mode = true;
        app.ui.tool = Tool::Brush;
        app.custom_titlebar = true;
        app.ui.theme = theme;
        app.session.prefs.edit(|prefs| prefs.interface.language = "en".into());
        PhotocraftApp::setup_context(&cc.egui_ctx, theme);
        app.set_theme(&cc.egui_ctx, theme);
        if wgpu && let Some(rs) = cc.wgpu_render_state.as_ref() {
            app.set_wgpu(rs.clone());
        }
        configure(&mut app);
        app
    });
    harness.run_steps(6);
    harness
}

fn make_world_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush;
    brush.size = size;
    brush.hardness = 0.90;
    brush.opacity = color[3];
    brush.color = color;
    brush.seed = 5000 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).expect("stroke brush");
    Stroke {
        id: StrokeId::new(&hex32(0x5100 + id)).expect("sid"),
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
        layer,
        preserve_alpha: false,
    }
}

fn apply_world_op(world: &mut WorldState, op_id: u128, author: OwnerId, device: WorldDeviceId, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(device).expect("seq");
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex32(0x5200 + op_id)).expect("oid"),
                canvas: world.canvas,
                author,
                device,
                sequence: seq,
                authority_epoch: 1,
                action,
            },
        })
        .expect("apply op");
}

fn setup_world(app: &mut PhotocraftApp, mode: WorldMode, collapsed: bool, with_sample_strokes: bool) {
    let canvas_id = CanvasId::new(&hex32(0x5001)).unwrap();
    let owner = OwnerId::new(&hex32(0x5002)).unwrap();
    let device = WorldDeviceId::new(&hex32(0x5003)).unwrap();
    let mut world = WorldState::new(canvas_id, owner, "Smoothing Studio".into()).unwrap();
    let cam = coordinates::home(canvas_id);

    if with_sample_strokes {
        let pts_a: Vec<[f64; 2]> = (0..40)
            .map(|i| {
                let t = i as f64 / 39.0;
                [-320.0 + t * 640.0, -25.0 + (t * std::f64::consts::TAU).sin() * 90.0]
            })
            .collect();
        let pts_b: Vec<[f64; 2]> = (0..32)
            .map(|i| {
                let t = i as f64 / 31.0;
                [-250.0 + t * 500.0, 95.0 - (t * std::f64::consts::PI * 1.5).cos() * 55.0]
            })
            .collect();
        let s1 = make_world_stroke(canvas_id, 1, owner, 0, pts_a, 14.0, [0.18, 0.45, 0.78, 1.0]);
        let s2 = make_world_stroke(canvas_id, 2, owner, 0, pts_b, 10.0, [0.84, 0.36, 0.24, 1.0]);
        apply_world_op(&mut world, 1, owner, device, Edit::AddStroke { stroke: s1 });
        apply_world_op(&mut world, 2, owner, device, Edit::AddStroke { stroke: s2 });
    }

    let world = Arc::new(world);
    let summary = CanvasSummary {
        canvas: canvas_id,
        owner,
        name: "Smoothing Studio".into(),
        initial_name: "Smoothing Studio".into(),
        revision: world.revision,
        epoch: 1,
        updated_ms: 1_795_200_005_000,
        import_origin: None,
    };
    app.session.worlds.mode = mode;
    let acct = Account { endpoint: if mode == WorldMode::Local { "local".into() } else { "https://komaphone.example.invalid".into() }, profile: owner, device };
    if mode == WorldMode::Local {
        app.session.worlds.local_account = Some(acct);
    } else {
        app.session.worlds.account = Some(acct);
    }
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![Person { profile: owner, display_name: "You".into() }];
    app.session.worlds.members = vec![Member { profile: owner, owner: true }];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world),
        display: world,
        pending: 0,
        viewer: Viewer { camera: cam, bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    });
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = collapsed;
    app.ui.world.active_drawer = WorldDockTab::Draw;
    app.ui.world.tool = WorldTool::Brush;
    let _ = komaphone_presets::select_preset(app, "Hard Round", true);
}

fn require_rect(ctx: &egui::Context, size: Vec2, id: &str) -> Rect {
    let rect = komaphone_workspace::control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    let vp = Rect::from_min_size(Pos2::ZERO, size).expand(0.5);
    assert!(vp.contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    assert!(rect.width() > 3.0 && rect.height() > 3.0, "control `{id}` collapsed at {size:?}: {rect:?}");
    rect
}

fn assert_single_row_ltr(ctx: &egui::Context, size: Vec2, ids: &[&str], max_dy: f32) {
    let rects: Vec<(&str, Rect)> = ids.iter().map(|&id| (id, require_rect(ctx, size, id))).collect();
    let base_y = rects[0].1.center().y;
    for (id, r) in &rects[1..] {
        assert!((r.center().y - base_y).abs() <= max_dy, "`{id}` not aligned on row at {size:?}: {r:?} vs y={base_y}");
    }
    for pair in rects.windows(2) {
        let (a_id, a) = pair[0];
        let (b_id, b) = pair[1];
        assert!(a.right() <= b.left() + 0.15, "`{a_id}` ({a:?}) overlaps/follows `{b_id}` ({b:?}) at {size:?}");
    }
}

fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn visit(shape: &Shape, out: &mut Vec<String>) {
        match shape {
            Shape::Text(t) => out.push(t.galley.text().to_owned()),
            Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for s in shapes {
        visit(&s.shape, &mut out);
    }
    out
}

fn collect_line_segments(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Pos2, Pos2)> {
    fn visit(shape: &Shape, out: &mut Vec<(Pos2, Pos2)>) {
        match shape {
            Shape::LineSegment { points, .. } => out.push((points[0], points[1])),
            Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for s in shapes {
        visit(&s.shape, &mut out);
    }
    out
}

fn pointer_btn(harness: &mut SmoothHarness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut SmoothHarness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(2);
}

fn click_control(harness: &mut SmoothHarness, size: Vec2, id: &str) {
    let pos = require_rect(&harness.ctx, size, id).center();
    click_pos(harness, pos);
}

fn type_value_into_field(harness: &mut SmoothHarness, size: Vec2, id: &str, text: &str) {
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.event(Event::Key { key: Key::A, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::COMMAND });
    harness.event(Event::Key { key: Key::A, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::COMMAND });
    harness.event(Event::Text(text.to_owned()));
    harness.event(Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
    harness.event(Event::Key { key: Key::Enter, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE });
    harness.run_steps(3);
}

fn settle_world(harness: &mut SmoothHarness) {
    let deadline = Instant::now() + Duration::from_secs(6);
    for _ in 0..50 {
        harness.run_steps(2);
        let snap = control::inspect(harness.state(), &harness.ctx);
        let ready = !snap["worldRender"]["rendered_revision"].is_null() && snap["worldRender"]["stats"]["is_refining"].as_bool() == Some(false);
        if ready || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    for _ in 0..8 {
        harness.step();
        harness.state_mut().ui.world.message = None;
        harness.state_mut().session.worlds.error = None;
    }
}

#[test]
fn smooth01_bar_and_popover_update_smoothing_and_propagate_to_stroke_brush_shared_and_local() {
    let size = vec2(1280.0, 720.0);
    for mode in [WorldMode::Shared, WorldMode::Local] {
        let mut harness = build_harness(size, ThemeKind::ProMedium, false, move |app| {
            setup_world(app, mode, false, false);
        });

        let bar_field = require_rect(&harness.ctx, size, "world.brush.smoothing");
        assert_eq!(bar_field, require_rect(&harness.ctx, size, "world.smoothing"));
        let _ = require_rect(&harness.ctx, size, "world.brush.smoothing.options");
        for id in SMOOTHING_POPUP_IDS {
            assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none(), "{mode:?}: popup control `{id}` must be hidden while closed");
        }

        // 1. Typing 45% on the floating pill sets enabled=true, amount=0.45.
        type_value_into_field(&mut harness, size, "world.brush.smoothing", "45");
        let sm = &harness.state().session.tools.brush.smoothing;
        assert!(sm.enabled, "{mode:?}: 45% must enable smoothing");
        assert!((sm.amount - 0.45).abs() < 0.01, "{mode:?}: expected 0.45, got {}", sm.amount);

        // 2. Typing 100% clamps cleanly to 1.0, and 0% sets enabled=false, amount=0.0.
        type_value_into_field(&mut harness, size, "world.brush.smoothing", "100");
        let sm = &harness.state().session.tools.brush.smoothing;
        assert!(sm.enabled && (sm.amount - 1.0).abs() < 1e-4, "{mode:?}: expected 100% enabled, got {sm:?}");

        type_value_into_field(&mut harness, size, "world.brush.smoothing", "0");
        let sm = &harness.state().session.tools.brush.smoothing;
        assert!(!sm.enabled && sm.amount == 0.0, "{mode:?}: expected 0% disabled, got {sm:?}");
        let sb_off = to_stroke_brush(&harness.state().session.tools.brush, 1.0, false).unwrap();
        assert!(sb_off.smoothing.is_none(), "{mode:?}: 0% smoothing must produce StrokeBrush.smoothing == None");

        // 3. Open the smoothing options popover and verify slider + all 4 checkboxes.
        click_control(&mut harness, size, "world.brush.smoothing.options");
        for id in SMOOTHING_POPUP_IDS {
            let _ = require_rect(&harness.ctx, size, id);
        }
        let texts = collect_shape_texts(&harness.output().shapes);
        for expected in ["Pulled String Mode", "Stroke Catch-Up", "Catch-Up on Stroke End", "Adjust for Zoom"] {
            assert!(texts.iter().any(|t| t == expected), "{mode:?}: missing smoothing popover label `{expected}` in {texts:?}");
        }

        // Click near 70% along the popover slider track.
        let slider_rect = require_rect(&harness.ctx, size, "world.brush.smoothing.slider");
        let track_left = slider_rect.left() + 5.0;
        let track_w = (slider_rect.width() - 10.0).max(1.0);
        click_pos(&mut harness, pos2(track_left + track_w * 0.70, slider_rect.center().y));
        let sm = &harness.state().session.tools.brush.smoothing;
        assert!(sm.enabled && (sm.amount - 0.70).abs() < 0.06, "{mode:?}: popover slider click expected ~0.70, got {sm:?}");

        // Toggle all 4 pulled-string / catch-up / zoom options via UI clicks.
        let before = harness.state().session.tools.brush.smoothing.clone();
        click_control(&mut harness, size, "world.brush.smoothing.pulledString");
        click_control(&mut harness, size, "world.brush.smoothing.catchUp");
        click_control(&mut harness, size, "world.brush.smoothing.catchUpOnEnd");
        click_control(&mut harness, size, "world.brush.smoothing.adjustForZoom");

        let after = harness.state().session.tools.brush.smoothing.clone();
        assert_eq!(after.pulled_string, !before.pulled_string, "{mode:?}: pulled_string must toggle");
        assert_eq!(after.catch_up, !before.catch_up, "{mode:?}: catch_up must toggle");
        assert_eq!(after.catch_up_on_end, !before.catch_up_on_end, "{mode:?}: catch_up_on_end must toggle");
        assert_eq!(after.adjust_for_zoom, !before.adjust_for_zoom, "{mode:?}: adjust_for_zoom must toggle");

        // Verify full propagation into StrokeBrush.smoothing.
        let sb = to_stroke_brush(&harness.state().session.tools.brush, 2.5, false).unwrap();
        let bs = sb.smoothing.expect("active smoothing propagates into StrokeBrush.smoothing");
        assert!((bs.amount - after.amount).abs() < 1e-4);
        assert_eq!(bs.pulled_string, after.pulled_string);
        assert_eq!(bs.catch_up, after.catch_up);
        assert_eq!(bs.catch_up_on_end, after.catch_up_on_end);
        assert_eq!(bs.adjust_for_zoom, after.adjust_for_zoom);
        assert!((bs.zoom - 2.5).abs() < 1e-4);

        // Close popover via toggle button and confirm popup control rects are forgotten.
        click_control(&mut harness, size, "world.brush.smoothing.options");
        for id in SMOOTHING_POPUP_IDS {
            assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none(), "{mode:?}: stale popup rect `{id}` after close");
        }

        // Start a real live stroke on the canvas with Pulled String Mode active and confirm the tether renders!
        let draw = require_rect(&harness.ctx, size, "world.drawing");
        let p0 = draw.center() - vec2(40.0, 20.0);
        let p1 = draw.center() + vec2(120.0, 50.0);
        pointer_btn(&mut harness, p0, PointerButton::Primary, true, Modifiers::NONE);
        harness.event(Event::PointerMoved(p1));
        harness.run_steps(2);
        assert!(harness.state().ui.world.unfinished(), "{mode:?}: drag must start live world stroke");
        let inner = draw.shrink2(vec2(48.0, 72.0));
        let tether_segments = collect_line_segments(&harness.output().shapes).into_iter().filter(|(a, b)| inner.contains(*a) && inner.contains(*b)).count();
        assert!(tether_segments >= 1, "{mode:?}: pulled-string tether must render during active smoothed stroke");
        pointer_btn(&mut harness, p1, PointerButton::Primary, false, Modifiers::NONE);
    }
}

#[test]
fn smooth01_preset_overrides_preserve_and_reset_smoothing_options_from_world_hud() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::ProMedium, false, |app| {
        setup_world(app, WorldMode::Shared, false, false);
    });

    let hard_preset = harness.state().session.tools.presets.iter().find(|p| p.name == "Hard Round").cloned().unwrap();
    let soft_preset = harness.state().session.tools.presets.iter().find(|p| p.name == "Soft Round").cloned().unwrap();
    assert!(!harness.state().ui.komaphone.dock.is_modified(&hard_preset));

    // Edit smoothing amount + all pulled-string options directly through the Infinite Canvas UI.
    type_value_into_field(&mut harness, size, "world.brush.smoothing", "55");
    click_control(&mut harness, size, "world.brush.smoothing.options");
    click_control(&mut harness, size, "world.brush.smoothing.pulledString");
    click_control(&mut harness, size, "world.brush.smoothing.catchUp");
    click_control(&mut harness, size, "world.brush.smoothing.catchUpOnEnd");
    click_control(&mut harness, size, "world.brush.smoothing.adjustForZoom");
    click_control(&mut harness, size, "world.brush.smoothing.options");

    // Mod badge & PresetOverride must reflect all smoothing edits immediately.
    let ov = harness.state().ui.komaphone.dock.active_override(&hard_preset).expect("Hard Round smoothing override");
    assert!((ov.smoothing_amount.unwrap() - 0.55).abs() < 0.01);
    assert_eq!(ov.smoothing_pulled_string, Some(true));
    assert_eq!(ov.smoothing_catch_up, Some(false));
    assert_eq!(ov.smoothing_catch_up_on_end, Some(false));
    assert_eq!(ov.smoothing_adjust_for_zoom, Some(false));
    let texts = collect_shape_texts(&harness.output().shapes);
    assert!(texts.iter().any(|t| t == "Mod"), "Brush Presets dock should show Mod badge after smoothing edit");

    // Switch to Soft Round -> stock smoothing defaults restored (zero cross-preset leak).
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Soft Round", true));
    harness.run_steps(2);
    let sm_soft = &harness.state().session.tools.brush.smoothing;
    assert_eq!(sm_soft.pulled_string, soft_preset.brush.smoothing.pulled_string);
    assert_eq!(sm_soft.catch_up, soft_preset.brush.smoothing.catch_up);
    assert_eq!(sm_soft.catch_up_on_end, soft_preset.brush.smoothing.catch_up_on_end);
    assert_eq!(sm_soft.adjust_for_zoom, soft_preset.brush.smoothing.adjust_for_zoom);
    assert!(!harness.state().ui.komaphone.dock.is_modified(&soft_preset));

    // Switch back to Hard Round -> all smoothing overrides restored.
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Hard Round", true));
    harness.run_steps(2);
    let sm_hard = &harness.state().session.tools.brush.smoothing;
    assert!(sm_hard.enabled && (sm_hard.amount - 0.55).abs() < 0.01);
    assert!(sm_hard.pulled_string);
    assert!(!sm_hard.catch_up);
    assert!(!sm_hard.catch_up_on_end);
    assert!(!sm_hard.adjust_for_zoom);

    // Eraser smoothing edits stay isolated from Brush's PresetOverride.
    click_control(&mut harness, size, "world.tool.eraser");
    type_value_into_field(&mut harness, size, "world.brush.smoothing", "80");
    assert_eq!(harness.state().ui.komaphone.dock.override_for("Hard Round"), Some(&ov));
    click_control(&mut harness, size, "world.tool.brush");

    // Reset restores Hard Round stock smoothing defaults and clears Mod badge.
    assert!(komaphone_presets::reset_preset(harness.state_mut(), "Hard Round"));
    harness.run_steps(2);
    assert!(!harness.state().ui.komaphone.dock.is_modified(&hard_preset));
    let sm_reset = &harness.state().session.tools.brush.smoothing;
    assert_eq!(sm_reset.enabled, hard_preset.brush.smoothing.enabled);
    assert!((sm_reset.amount - hard_preset.brush.smoothing.amount).abs() < 1e-4);
    assert_eq!(sm_reset.pulled_string, hard_preset.brush.smoothing.pulled_string);
    assert_eq!(sm_reset.catch_up, hard_preset.brush.smoothing.catch_up);
    assert_eq!(sm_reset.catch_up_on_end, hard_preset.brush.smoothing.catch_up_on_end);
    assert_eq!(sm_reset.adjust_for_zoom, hard_preset.brush.smoothing.adjust_for_zoom);
}

#[test]
fn smooth01_layout_no_overlap_or_clipping_1280x720_dock_open_and_closed_shared_and_local() {
    let size = vec2(1280.0, 720.0);
    for (mode, theme, collapsed) in [
        (WorldMode::Shared, ThemeKind::ProMedium, false),
        (WorldMode::Shared, ThemeKind::ProLight, false),
        (WorldMode::Shared, ThemeKind::ProMedium, true),
        (WorldMode::Local, ThemeKind::ProMedium, false),
        (WorldMode::Local, ThemeKind::ProMedium, true),
    ] {
        let mut harness = build_harness(size, theme, false, move |app| {
            setup_world(app, mode, collapsed, false);
            let _ = komaphone_presets::select_preset(app, "Watercolor Wash", true);
            let _ = app.run(
                "tools.setBrush",
                json!({
                    "brush": {
                        "mode": "Multiply",
                        "size": 125.0,
                        "opacity": 1.0,
                        "flow": 1.0,
                        "smoothing": { "enabled": true, "amount": 1.0, "pulledString": true },
                    }
                }),
            );
        });

        let draw = require_rect(&harness.ctx, size, "world.drawing");
        let brush_ids = [
            "world.brush.preset",
            "world.brush.mode",
            "world.width",
            "world.opacity",
            "world.flow",
            "world.hardness",
            "world.brush.smoothing",
            "world.brush.smoothing.options",
            "world.brush.lockWidth",
            "world.brush.settings",
        ];

        for tool_id in ["world.tool.brush", "world.tool.pencil", "world.tool.eraser"] {
            click_control(&mut harness, size, tool_id);
            let active_ids: Vec<&str> =
                if tool_id == "world.tool.eraser" { brush_ids.iter().copied().filter(|id| *id != "world.brush.mode").collect() } else { brush_ids.to_vec() };
            assert_single_row_ltr(&harness.ctx, size, &active_ids, 2.0);
            for &id in &active_ids {
                let r = require_rect(&harness.ctx, size, id);
                assert!(
                    r.left() >= draw.left() && r.right() <= draw.right() && r.top() >= draw.top() && r.bottom() <= draw.bottom(),
                    "{mode:?}/{theme:?}/collapsed={collapsed}/{tool_id}: `{id}` clipped outside canvas {draw:?}: {r:?}"
                );
            }
            let pill_rect = harness.ctx.memory(|m| m.area_rect(egui::Id::unique("world-studio-pill"))).expect("world-studio-pill area rect");
            assert!(
                pill_rect.left() >= draw.left() - 0.5 && pill_rect.right() <= draw.right() + 0.5,
                "{mode:?}/{theme:?}/collapsed={collapsed}/{tool_id}: pill {pill_rect:?} overflows canvas {draw:?}"
            );
            let texts = collect_shape_texts(&harness.output().shapes);
            assert!(texts.iter().any(|t| t == "Smooth"), "{mode:?}/{tool_id}: missing Smooth label");
            assert!(texts.iter().any(|t| t == "Brush Settings (F5)"), "{mode:?}/{tool_id}: missing Brush Settings (F5)");
            assert!(texts.iter().any(|t| t == "Size: Screen" || t == "Size: Canvas"), "{mode:?}/{tool_id}: missing Size: Screen/Canvas");
        }

        // Popover stays strictly inside 1280x720 when opened on Brush.
        click_control(&mut harness, size, "world.tool.brush");
        click_control(&mut harness, size, "world.brush.smoothing.options");
        for id in SMOOTHING_POPUP_IDS {
            let _ = require_rect(&harness.ctx, size, id);
        }

        // Switching to non-brush tools closes popover and forgets all smoothing rects.
        for non_brush in ["world.tool.fill", "world.tool.line", "world.tool.rectangle", "world.tool.eyedropper", "world.tool.pan"] {
            click_control(&mut harness, size, non_brush);
            for id in ["world.brush.smoothing", "world.smoothing", "world.brush.smoothing.options"].into_iter().chain(SMOOTHING_POPUP_IDS) {
                assert!(
                    komaphone_workspace::control_rect(&harness.ctx, id).is_none(),
                    "{mode:?}: stale smoothing rect `{id}` remained after selecting `{non_brush}`"
                );
            }
        }
    }
}

#[test]
fn smooth01_capture_screenshot_1280x720_wgpu() {
    let Ok(out_path) = std::env::var("KOMAPHONE_SMOOTH01_SHOT") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::ProMedium, true, |app| {
        setup_world(app, WorldMode::Shared, false, true);
        let _ = app.run(
            "tools.setBrush",
            json!({
                "brush": {
                    "size": 18.0,
                    "smoothing": {
                        "enabled": true,
                        "amount": 0.45,
                        "pulledString": true,
                        "catchUp": true,
                        "catchUpOnEnd": true,
                        "adjustForZoom": true,
                    }
                }
            }),
        );
    });
    settle_world(&mut harness);
    click_control(&mut harness, size, "world.brush.smoothing.options");
    harness.run_steps(6);

    for id in ["world.brush.smoothing", "world.brush.smoothing.options"].into_iter().chain(SMOOTHING_POPUP_IDS) {
        let _ = require_rect(&harness.ctx, size, id);
    }

    let path = PathBuf::from(out_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    harness.render().expect("wgpu offscreen render").save(&path).expect("save screenshot PNG");
}
