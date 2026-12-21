//! Phase 1 Track 3 UI integration tests & opt-in offscreen wgpu PNG captures:
//! - `TBF-04`: Shared Canvas Layers panel 2-row active-layer header (grouped 16-mode Blend Mode
//!   ComboBox + Alpha Lock toggle chip), per-row `short_badge()` + `grid-3x3` glyph, below-stack
//!   `Alpha lock on` notice with zero vertical shift, disabled Alpha Lock while full-locked,
//!   HUD Layers button tooltip & popover badges, and `control::inspect` `roomControls` + `worldScene.layers`.
//! - `S-03b`: Idle (hollow ring), actively drawing (solid dot), and away (dimmed hollow ring)
//!   peer layer indicators across dark and light themes with split tooltips.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Color32, Event, Modifiers, PointerButton, Pos2, Rect, Shape, Vec2, vec2};
use egui_kittest::kittest::Queryable;
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::{DeviceId, Participant, ParticipantId};
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, LayerBlendMode, OpId, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Peer, Person, PreviewStyle},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_presets;
use photocraft_ui_egui::komaphone_quick_wheel::record_recent_color;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::theme::{ThemeKind, Tokens};
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Phase1Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://phase1-ui.example.invalid";
const LOGICAL_SIZE: Vec2 = vec2(1280.0, 720.0);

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

fn build_harness(
    size: Vec2,
    theme: ThemeKind,
    wgpu: bool,
    with_worlds_db: bool,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
) -> (Phase1Harness, Option<tempfile::TempDir>) {
    let temp = with_worlds_db.then(|| tempfile::tempdir().expect("create tempdir"));
    let worlds_path = temp.as_ref().map(|d| d.path().join("worlds.sqlite3"));
    let mut builder = egui_kittest::Harness::builder().with_size(size).with_pixels_per_point(1.0).with_step_dt(1.0 / 60.0).with_max_steps(64);
    if wgpu {
        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        builder = builder.with_render_options(render_options).wgpu();
    }
    let mut harness = builder.build_eframe(move |cc| {
        let mut session = Session::new();
        if let Some(path) = worlds_path {
            session.enable_worlds(path, Default::default()).expect("enable worlds");
        }
        let services = Services { check_updates: Some(offline_update_stub()), ..Services::default() };
        let mut app = PhotocraftApp::new(session, services);
        app.ui.komaphone.enabled = true;
        app.ui.tool = Tool::Brush;
        app.custom_titlebar = true;
        app.ui.theme = theme;
        app.ui.komaphone.home_gallery_requested = true;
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
    assert_eq!(Tokens::get(&harness.ctx).kind, theme, "theme reverted from {theme:?}");
    (harness, temp)
}

fn require_rect(ctx: &egui::Context, size: Vec2, id: &str) -> Rect {
    let rect = komaphone_workspace::control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    let vp = Rect::from_min_size(Pos2::ZERO, size).expand(0.5);
    assert!(vp.contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    assert!(rect.width() > 3.0 && rect.height() > 3.0, "control `{id}` collapsed at {size:?}: {rect:?}");
    rect
}

fn pointer_btn(harness: &mut Phase1Harness, pos: Pos2, button: PointerButton, pressed: bool) {
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE });
    harness.step();
}

fn click_pos(harness: &mut Phase1Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true);
    pointer_btn(harness, pos, PointerButton::Primary, false);
}

fn click_control(harness: &mut Phase1Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let r = require_rect(&harness.ctx, size, id);
    click_pos(harness, r.center());
    harness.run_steps(4);
}

fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn visit(shape: &Shape, clip: Rect, out: &mut Vec<String>) {
        match shape {
            Shape::Text(text) => {
                if text.visual_bounding_rect().intersect(clip).is_positive() {
                    out.push(text.galley.text().to_owned());
                }
            }
            Shape::Vec(list) => {
                for item in list {
                    visit(item, clip, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        visit(&clipped.shape, clipped.clip_rect, &mut out);
    }
    out
}

fn collect_circles_in(shapes: &[egui::epaint::ClippedShape], region: Rect) -> Vec<(Pos2, f32, Color32, f32, Color32)> {
    fn visit(shape: &Shape, clip: Rect, region: Rect, out: &mut Vec<(Pos2, f32, Color32, f32, Color32)>) {
        match shape {
            Shape::Circle(c) if clip.contains(c.center) && region.contains(c.center) => {
                out.push((c.center, c.radius, c.fill, c.stroke.width, c.stroke.color));
            }
            Shape::Vec(list) => {
                for item in list {
                    visit(item, clip, region, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        visit(&clipped.shape, clipped.clip_rect, region, &mut out);
    }
    out
}

fn set_signed_in_maya(app: &mut PhotocraftApp) {
    let profile = Participant { id: ParticipantId::new(&hex32(1)).expect("pid"), device: DeviceId::new(&hex32(11)).expect("did"), display_name: "Maya".into() };
    app.session.rooms.status = serde_json::from_value(json!({
        "hosted": true,
        "signed_in": true,
        "paired": true,
        "polling": true,
        "connected": true,
        "pending": 0,
        "blocked": false,
        "endpoint": DEFAULT_ENDPOINT,
        "profile": {
            "id": profile.id.as_str(),
            "device": profile.device.as_str(),
            "display_name": profile.display_name,
        }
    }))
    .expect("rooms status");
}

fn make_world_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush;
    brush.size = size;
    brush.hardness = 0.90;
    brush.opacity = color[3];
    brush.color = color;
    brush.seed = 4000 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).expect("stroke brush");
    Stroke {
        id: StrokeId::new(&hex32(0xD400 + id)).expect("sid"),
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
                id: OpId::new(&hex32(0xE400 + op_id)).expect("oid"),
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

fn setup_phase1_world(app: &mut PhotocraftApp, with_sqlite: bool) {
    let owner = OwnerId::new(&hex32(0x1001)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2001)).expect("dev");
    let cid = CanvasId::new(&hex32(0xC101)).expect("cid");
    if with_sqlite {
        app.session.world_open(cid).expect("world_open sqlite");
    }
    let mut world = WorldState::new(cid, owner, "Harbor Twilight".into()).expect("world");
    let mut op = 1u128;
    for (layer, pts, size, color) in [
        (1u8, vec![[-360.0, -90.0], [360.0, -90.0]], 220.0, [0.34, 0.56, 0.84, 1.0]),
        (2, vec![[-360.0, 80.0], [360.0, 80.0]], 180.0, [0.16, 0.42, 0.56, 1.0]),
        (4, vec![[-160.0, 45.0], [0.0, -85.0], [160.0, 45.0]], 52.0, [0.88, 0.44, 0.28, 1.0]),
        (5, vec![[-110.0, 35.0], [20.0, -40.0], [130.0, 45.0]], 38.0, [0.38, 0.28, 0.58, 0.85]),
        (6, vec![[170.0, -105.0], [174.0, -105.0]], 74.0, [0.98, 0.86, 0.42, 0.95]),
    ] {
        apply_world_op(&mut world, op, owner, dev, Edit::AddStroke { stroke: make_world_stroke(cid, op, owner, layer, pts, size, color) });
        op += 1;
    }

    for (idx, (name, opacity, locked, blend_mode, lock_alpha)) in [
        ("Paper Base", 1.0_f32, true, LayerBlendMode::Normal, false),
        ("Sky Gradient", 0.90, false, LayerBlendMode::Normal, false),
        ("Water Flats", 1.0, false, LayerBlendMode::Normal, false),
        ("Dock Timber", 1.0, false, LayerBlendMode::Normal, false),
        ("Characters", 1.0, false, LayerBlendMode::Normal, true),
        ("Soft Shadows", 0.78, false, LayerBlendMode::Multiply, true),
        ("Lantern Glow", 0.85, false, LayerBlendMode::Luminosity, false),
        ("Ink Lineart", 1.0, true, LayerBlendMode::Multiply, false),
    ]
    .into_iter()
    .enumerate()
    {
        let exp = world.layers_revision;
        apply_world_op(
            &mut world,
            op,
            owner,
            dev,
            Edit::UpdateLayer { layer: idx as u8, name: name.into(), opacity, locked, blend_mode, lock_alpha, expected_revision: exp },
        );
        op += 1;
    }

    let summary = CanvasSummary {
        canvas: cid,
        owner,
        name: world.name.clone(),
        initial_name: world.name.clone(),
        revision: world.revision,
        epoch: 1,
        updated_ms: 1_795_200_000_000,
        import_origin: None,
    };
    let world_arc = Arc::new(world);

    // Add 3 remote collaborators demonstrating S-03b solid (drawing), crisp hollow (idle-active), and dimmed hollow (idle-away) layer dots:
    // - Alice: actively drawing on Layer 6 ("Lantern Glow")
    // - Bob: idle-active cursor on Layer 5 ("Soft Shadows")
    // - Cara: idle-away (cursor None, away_since in the past) on Layer 5 ("Soft Shadows") and also visible beside Bob!
    // - Dana: idle-active on Layer 4 ("Characters")
    let home = coordinates::home(cid);
    let pt_b = coordinates::point(&home.region, [80.0, 30.0]).expect("pt_b");
    let pt_d = coordinates::point(&home.region, [-120.0, 40.0]).expect("pt_d");
    let alice = OwnerId::new(&hex32(0x3001)).expect("alice");
    let bob = OwnerId::new(&hex32(0x3002)).expect("bob");
    let cara = OwnerId::new(&hex32(0x3003)).expect("cara");
    let dana = OwnerId::new(&hex32(0x3004)).expect("dana");
    let dev_a = WorldDeviceId::new(&hex32(0x4001)).expect("dev_a");
    let dev_b = WorldDeviceId::new(&hex32(0x4002)).expect("dev_b");
    let dev_c = WorldDeviceId::new(&hex32(0x4003)).expect("dev_c");
    let dev_d = WorldDeviceId::new(&hex32(0x4004)).expect("dev_d");

    app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![
        Person { profile: owner, display_name: "Maya".into() },
        Person { profile: alice, display_name: "Alice".into() },
        Person { profile: bob, display_name: "Bob".into() },
        Person { profile: cara, display_name: "Cara".into() },
        Person { profile: dana, display_name: "Dana".into() },
    ];
    app.session.worlds.members = vec![
        Member { profile: owner, owner: true },
        Member { profile: alice, owner: false },
        Member { profile: bob, owner: false },
        Member { profile: cara, owner: false },
        Member { profile: dana, owner: false },
    ];
    app.session.worlds.peers = vec![
        Peer {
            profile: alice,
            device: dev_a,
            camera: home.clone(),
            preview: vec![[-40.0, -30.0], [20.0, -10.0]],
            cursor: Some(coordinates::point(&home.region, [20.0, -10.0]).expect("pt_a")),
            stroke: Some(PreviewStyle {
                id: StrokeId::new(&hex32(0x9001)).expect("sid"),
                anchor: home.region,
                width: 8.0,
                color: Srgba { rgba: [0.95, 0.72, 0.25, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                layer: 6,
                preserve_alpha: false,
            }),
            expires_at_ms: u64::MAX,
            active_layer: 6,
        },
        Peer { profile: bob, device: dev_b, camera: home.clone(), preview: vec![], cursor: Some(pt_b), stroke: None, expires_at_ms: u64::MAX, active_layer: 5 },
        Peer { profile: cara, device: dev_c, camera: home.clone(), preview: vec![], cursor: None, stroke: None, expires_at_ms: u64::MAX, active_layer: 5 },
        Peer {
            profile: dana,
            device: dev_d,
            camera: home.clone(),
            preview: vec![],
            cursor: Some(pt_d),
            stroke: None,
            expires_at_ms: u64::MAX,
            active_layer: 4,
        },
    ];

    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer {
            camera: home.clone(),
            bookmarks: vec![Bookmark { name: "Harbor".into(), camera: home }],
            review: None,
            active_layer: 5, // Soft Shadows (Multiply, 78%, Alpha Lock ON)
            hidden_layers: 0,
        },
        notice: None,
    });
    set_signed_in_maya(app);
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = false;
    app.ui.world.active_drawer = WorldDockTab::Draw;
    app.ui.world.tool = WorldTool::Brush;
    for rgb in [[0.88, 0.44, 0.28], [0.34, 0.56, 0.84], [0.98, 0.86, 0.42], [0.38, 0.28, 0.58]] {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.run("tools.setColors", json!({ "foreground": [0.38, 0.28, 0.58, 1.0], "background": [0.95, 0.92, 0.84, 1.0] })).expect("colors");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
}

#[test]
fn phase1_layers_blend_mode_alpha_lock_inspect_and_hud_badges() {
    let (mut harness, _tmp) = build_harness(LOGICAL_SIZE, ThemeKind::Pro, false, true, |app| setup_phase1_world(app, true));

    // 1. Verify Layers panel header controls, badges, and Alpha Lock notice in dark theme.
    let blend_rect = require_rect(&harness.ctx, LOGICAL_SIZE, "world.layer.blendMode");
    let alpha_rect = require_rect(&harness.ctx, LOGICAL_SIZE, "world.layer.lockAlpha");
    let opacity_rect = require_rect(&harness.ctx, LOGICAL_SIZE, "world.layer.opacity");
    assert!(blend_rect.right() <= alpha_rect.left() + 0.5, "Blend Mode and Alpha Lock chip must not overlap: {blend_rect:?} vs {alpha_rect:?}");
    assert!(blend_rect.bottom() <= opacity_rect.top() + 2.0, "Row 1 must sit above Row 2 Opacity: {blend_rect:?} vs {opacity_rect:?}");

    let texts = collect_shape_texts(&harness.output().shapes);
    assert!(texts.iter().any(|t| t == "Multiply"), "active Multiply blend mode label must appear: {texts:?}");
    assert!(texts.iter().any(|t| t == "Alpha"), "Alpha Lock chip label must appear: {texts:?}");
    assert!(texts.iter().any(|t| t == "Mul"), "passive Mul row badge must appear: {texts:?}");
    assert!(texts.iter().any(|t| t == "Lum"), "passive Lum row badge must appear: {texts:?}");
    assert!(texts.iter().any(|t| t == "Alpha lock on — painting stays inside existing pixels"), "Alpha lock notice must appear below stack: {texts:?}");

    // 2. Verify control::inspect exposes world.layer.blendMode, world.layer.lockAlpha, and worldScene.layers.
    let snap = control::inspect(harness.state(), &harness.ctx);
    assert!(snap["roomControls"].get("world.layer.blendMode").is_some(), "inspect missing world.layer.blendMode");
    assert!(snap["roomControls"].get("world.layer.lockAlpha").is_some(), "inspect missing world.layer.lockAlpha");
    let layers_json = snap["worldScene"]["layers"].as_array().expect("worldScene.layers array");
    assert_eq!(layers_json.len(), 8);
    assert_eq!(layers_json[5]["name"], json!("Soft Shadows"));
    assert_eq!(layers_json[5]["blendMode"], json!("multiply"));
    assert_eq!(layers_json[5]["lockAlpha"], json!(true));
    assert_eq!(layers_json[6]["blendMode"], json!("luminosity"));
    assert_eq!(layers_json[6]["lockAlpha"], json!(false));

    // 3. Toggle Alpha Lock OFF via UI click -> dispatches komaphone.world.updateLayer immediately.
    click_control(&mut harness, LOGICAL_SIZE, "world.layer.lockAlpha");
    let after_off = &harness.state().session.worlds.active.as_ref().unwrap().display.layers[5];
    assert!(!after_off.lock_alpha, "clicking Alpha Lock chip must disable lock_alpha");
    let texts_off = collect_shape_texts(&harness.output().shapes);
    assert!(!texts_off.iter().any(|t| t == "Alpha lock on — painting stays inside existing pixels"), "notice must disappear when Alpha Lock is toggled off");

    // 4. Open grouped Blend Mode ComboBox and select "Screen" -> updates active layer immediately.
    click_control(&mut harness, LOGICAL_SIZE, "world.layer.blendMode");
    let open_texts = collect_shape_texts(&harness.output().shapes);
    for mode in ["Normal", "Darken", "Multiply", "Screen", "Overlay", "Difference", "Luminosity"] {
        assert!(open_texts.iter().any(|t| t == mode), "open Blend Mode popup missing `{mode}`: {open_texts:?}");
    }
    let screen_node = harness.get_by_label("Screen");
    let screen_rect = screen_node.rect();
    click_pos(&mut harness, screen_rect.center());
    harness.run_steps(4);
    assert_eq!(
        harness.state().session.worlds.active.as_ref().unwrap().display.layers[5].blend_mode,
        LayerBlendMode::Screen,
        "selecting Screen from ComboBox must update active layer blend_mode"
    );

    // 5. Collapse right dock and open HUD Layers popover -> verify passive badges (`Scr`, `Lum`, `Mul`) render cleanly.
    harness.state_mut().ui.world.sidebar_collapsed = true;
    harness.run_steps(4);
    click_control(&mut harness, LOGICAL_SIZE, "world.hud.layer");
    harness.run_steps(4);
    let hud_texts = collect_shape_texts(&harness.output().shapes);
    assert!(hud_texts.iter().any(|t| t == "Scr"), "HUD Layers popover missing `Scr` badge: {hud_texts:?}");
    assert!(hud_texts.iter().any(|t| t == "Lum"), "HUD Layers popover missing `Lum` badge: {hud_texts:?}");
    assert!(hud_texts.iter().any(|t| t == "Mul"), "HUD Layers popover missing `Mul` badge: {hud_texts:?}");
}

#[test]
fn phase1_s03b_idle_drawing_away_peer_layer_dots_dark_and_light() {
    for theme in [ThemeKind::Pro, ThemeKind::ProLight, ThemeKind::ProMedium, ThemeKind::BreezeDark] {
        let (mut harness, _tmp) = build_harness(LOGICAL_SIZE, theme, false, false, |app| setup_phase1_world(app, false));
        // Advance time past `PEER_AWAY_ENTER_SECS` so Cara (cursor: None) transitions from ActiveDwell to Away.
        harness.ctx.input_mut(|i| i.time = 5.0);
        harness.run_steps(4);

        // Layer 6 ("Lantern Glow") has Alice actively drawing -> solid filled dot (`fill != TRANSPARENT`, `stroke.width == 0.0`).
        let sel6 = require_rect(&harness.ctx, LOGICAL_SIZE, "world.layer.6.select");
        let circles6 = collect_circles_in(&harness.output().shapes, sel6);
        assert!(
            circles6.iter().any(|(_, r, fill, sw, _)| (*r - 3.0).abs() < 0.2 && *fill != Color32::TRANSPARENT && *sw == 0.0),
            "{theme:?}: expected solid drawing dot on layer 6: {circles6:?}"
        );

        // Layer 5 ("Soft Shadows") has Bob (idle-active -> crisp hollow stroke 1.5) and Cara (idle-away -> dimmed hollow stroke 1.25).
        let sel5 = require_rect(&harness.ctx, LOGICAL_SIZE, "world.layer.5.select");
        let circles5 = collect_circles_in(&harness.output().shapes, sel5);
        assert!(
            circles5.iter().any(|(_, r, fill, sw, _)| (*r - 3.0).abs() < 0.2 && *fill == Color32::TRANSPARENT && (*sw - 1.5).abs() < 0.05),
            "{theme:?}: expected crisp hollow idle-active ring on layer 5: {circles5:?}"
        );
        assert!(
            circles5.iter().any(|(_, r, fill, sw, _)| (*r - 3.0).abs() < 0.2 && *fill == Color32::TRANSPARENT && (*sw - 1.25).abs() < 0.05),
            "{theme:?}: expected dimmed hollow idle-away ring on layer 5: {circles5:?}"
        );

        // Hover layer 5 row and verify tooltip includes blend mode, Alpha locked, and `On this layer: Bob, Cara (away)`.
        harness.event(Event::PointerMoved(sel5.center()));
        let mut found_tip = false;
        for step in 1..=12 {
            harness.ctx.input_mut(|i| i.time = 5.0 + step as f64 * 0.12);
            harness.step();
            let texts = collect_shape_texts(&harness.output().shapes);
            if texts.iter().any(|t| t.contains("Multiply") && t.contains("Alpha locked") && t.contains("On this layer: Bob, Cara (away)")) {
                found_tip = true;
                break;
            }
        }
        assert!(found_tip, "{theme:?}: missing enriched layer 5 tooltip with Multiply, Alpha locked, and Bob/Cara (away)");
    }
}

fn settle_world(harness: &mut Phase1Harness) {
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
    for _ in 0..16 {
        harness.step();
        harness.state_mut().ui.world.message = None;
        harness.state_mut().session.worlds.error = None;
    }
}

fn save_shot(out_dir: &Path, name: &str, theme: ThemeKind, configure: impl FnOnce(&mut PhotocraftApp) + 'static, after: impl FnOnce(&mut Phase1Harness)) {
    let (mut harness, _tmp) = build_harness(LOGICAL_SIZE, theme, true, false, configure);
    after(&mut harness);
    harness.run_steps(6);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!((img.width(), img.height()), (LOGICAL_SIZE.x as u32, LOGICAL_SIZE.y as u32));
    let path = out_dir.join(name);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn phase1_world_ui_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_PHASE1_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create phase1 screenshot dir");

    let prepare_away_and_settle = |h: &mut Phase1Harness| {
        settle_world(h);
        // Advance time past `PEER_AWAY_ENTER_SECS` so Cara displays as dimmed hollow ring alongside Bob (crisp hollow) and Alice (solid dot).
        h.ctx.input_mut(|i| i.time = 6.0);
        h.run_steps(6);
    };

    // 1. Dark theme (Pro): Layers panel with Multiply + active Alpha Lock chip + per-row Mul/Lum badges + grid-3x3 glyph + Alpha lock notice + solid/hollow/dimmed peer dots.
    save_shot(&out_dir, "01-phase1-dark-layers-blend-alpha-peers-1280x720.png", ThemeKind::Pro, |app| setup_phase1_world(app, false), prepare_away_and_settle);

    // 2. Light theme (ProLight): identical state verifying light-theme contrast on badges, Alpha Lock chip, notice, and solid/hollow/dimmed peer dots.
    save_shot(
        &out_dir,
        "02-phase1-light-layers-blend-alpha-peers-1280x720.png",
        ThemeKind::ProLight,
        |app| setup_phase1_world(app, false),
        prepare_away_and_settle,
    );

    // 3. Dark theme (Pro): Open grouped 16-mode Blend Mode ComboBox showing category separators.
    save_shot(
        &out_dir,
        "03-phase1-dark-blend-dropdown-open-1280x720.png",
        ThemeKind::Pro,
        |app| setup_phase1_world(app, false),
        |h| {
            prepare_away_and_settle(h);
            click_control(h, LOGICAL_SIZE, "world.layer.blendMode");
            h.run_steps(6);
        },
    );

    // 4. Dark theme (Pro): Collapsed dock with HUD Layers popover open showing badges, alpha glyphs, padlock, and peer dots.
    save_shot(
        &out_dir,
        "04-phase1-dark-hud-layers-popover-badges-1280x720.png",
        ThemeKind::Pro,
        |app| {
            setup_phase1_world(app, false);
            app.ui.world.sidebar_collapsed = true;
        },
        |h| {
            prepare_away_and_settle(h);
            click_control(h, LOGICAL_SIZE, "world.hud.layer");
            h.run_steps(6);
        },
    );

    // 5. Light theme (ProLight): Collapsed dock with HUD Layers popover open.
    save_shot(
        &out_dir,
        "05-phase1-light-hud-layers-popover-badges-1280x720.png",
        ThemeKind::ProLight,
        |app| {
            setup_phase1_world(app, false);
            app.ui.world.sidebar_collapsed = true;
        },
        |h| {
            prepare_away_and_settle(h);
            click_control(h, LOGICAL_SIZE, "world.hud.layer");
            h.run_steps(6);
        },
    );
}
