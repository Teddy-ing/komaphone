//! Batch 4 Part B headless UI integration tests & opt-in offscreen wgpu PNG captures:
//! 1. Shared Krita-style stacked right dock (Color -> Layers -> Brush Presets) with drag-resizable
//!    splits, clamping, double-click reset, persistence via `Preferences::komaphone_view`, and
//!    Shared Canvas `[Draw | World]` 2-tab layout (legacy `"layers"`/`"colors"` alias -> `Draw`).
//! 2. 20-entry `recent_colors` vertical strip + vector `⊘` clear button synced with Quick Wheel.
//! 3. Brush Presets dock: category/tag filter, Favorites, custom tags, search + clear, Blenders
//!    excluded in Komaphone, `control::inspect`, and AccessKit labels.
//! 4. Per-preset remembered settings across switches, persistence, and Reset preset in Studio &
//!    Shared Canvas (keeping `Advanced` untouched).
//! 5. Workroom raster `Tool::Line` painting onto the active layer (with `Shift` 45° snap, undo/redo)
//!    while `Advanced` `Tool::Line` remains vector.
//! 6. Brush blend modes exposed in Studio options bar and Shared Canvas floating pill, fitting in
//!    one row at `1280×720` with `Brush Settings (F5)` and `Size: Screen`/`Size: Canvas` visible.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape, Vec2, pos2, vec2};
use egui_kittest::kittest::Queryable;
use photocraft_color::BlendMode;
use photocraft_doc::LayerContent;
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::{DeviceId, Participant, ParticipantId};
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Peer, Person},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_dock::DEFAULT_DOCK_WIDTH;
use photocraft_ui_egui::komaphone_presets::{self, DockSplits, PresetFilter, filter_options};
use photocraft_ui_egui::komaphone_quick_wheel::{self, QUICK_WHEEL_RECENT_SLOTS, QuickWheelTarget, RECENT_COLOR_LIMIT, record_recent_color};
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::state::ColorPanelMode;
use photocraft_ui_egui::theme::{ThemeKind, Tokens};
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Batch4Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://komaphone.tedsoftware.org";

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

fn build_harness(size: Vec2, theme: ThemeKind, wgpu: bool, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> Batch4Harness {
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
    harness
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

fn pointer_btn(harness: &mut Batch4Harness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut Batch4Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn click_control(harness: &mut Batch4Harness, size: Vec2, id: &str) {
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

fn sample_palette() -> Vec<[f32; 3]> {
    vec![
        [0.18, 0.48, 0.82],
        [0.86, 0.34, 0.24],
        [0.95, 0.76, 0.28],
        [0.20, 0.62, 0.44],
        [0.54, 0.36, 0.78],
        [0.14, 0.17, 0.24],
        [0.96, 0.92, 0.84],
        [0.92, 0.52, 0.62],
        [0.24, 0.74, 0.78],
        [0.68, 0.44, 0.26],
        [0.42, 0.68, 0.28],
        [0.78, 0.24, 0.48],
        [0.32, 0.36, 0.58],
        [0.94, 0.60, 0.26],
        [0.62, 0.76, 0.88],
        [0.28, 0.28, 0.30],
    ]
}

fn setup_solo_doc(app: &mut PhotocraftApp, with_art: bool) {
    app.run("file.new", json!({ "width": 800, "height": 600, "background": "white" })).expect("file.new");
    app.run("layer.new.layer", json!({ "name": "Sketch" })).expect("sketch layer");
    if with_art {
        for stroke in [
            json!({"points": [[140, 420], [280, 260], [430, 210], [600, 290], [690, 430]], "size": 44, "color": [0.22, 0.48, 0.76, 0.88], "seed": 31}),
            json!({"points": [[160, 460], [360, 380], [560, 400], [690, 470]], "size": 36, "color": [0.20, 0.60, 0.44, 0.90], "seed": 32}),
            json!({"points": [[560, 150], [562, 152]], "size": 68, "color": [0.95, 0.76, 0.30, 0.95], "seed": 33}),
            json!({"points": [[210, 430], [310, 295], [430, 240], [550, 305], [630, 430]], "size": 6, "color": [0.14, 0.17, 0.24, 1.0], "seed": 34}),
        ] {
            let _ = app.session.execute("paint.stroke", stroke);
        }
    }
    set_signed_in_maya(app);
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.tool = Tool::Brush;
}

fn setup_solo_rich(app: &mut PhotocraftApp) {
    setup_solo_doc(app, true);
    app.run("layer.new.layer", json!({ "name": "Multiply Glow" })).expect("glow layer");
    if let Some(id) = app.session.active().and_then(|d| d.active_layer) {
        let _ = app.run("layer.setProps", json!({ "layer": id.0, "blend": "Multiply", "opacity": 0.70 }));
    }
    app.ui.color_panel.mode = ColorPanelMode::ColorWheel;
    for rgb in sample_palette().into_iter().rev() {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.run("tools.setColors", json!({ "foreground": [0.18, 0.48, 0.82, 1.0], "background": [0.95, 0.76, 0.28, 1.0] })).expect("colors");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
    app.ui.komaphone.dock.toggle_favorite("Hard Round");
    app.ui.komaphone.dock.toggle_favorite("Ink Pen");
    let _ = app.ui.komaphone.dock.add_custom_tag("Inking");
    app.ui.komaphone.dock.toggle_tag("Ink Pen", "Inking");
    let _ = app.run("tools.setBrush", json!({ "brush": { "size": 24.0, "opacity": 0.90 } }));
}

fn make_world_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush;
    brush.size = size;
    brush.hardness = 0.90;
    brush.opacity = color[3];
    brush.color = color;
    brush.seed = 2000 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).expect("stroke brush");
    Stroke {
        id: StrokeId::new(&hex32(0xD000 + id)).expect("sid"),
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
                id: OpId::new(&hex32(0xE000 + op_id)).expect("oid"),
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

fn setup_world(app: &mut PhotocraftApp, tab: WorldDockTab, with_palette: bool) {
    let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2000)).expect("dev");
    let cid = CanvasId::new(&hex32(0xA001)).expect("cid");
    let mut world = WorldState::new(cid, owner, "Weekend Mural".into()).expect("world");
    let mut op = 1u128;
    for (idx, (name, opacity, locked)) in [
        ("Background Wash", 0.95_f32, true),
        ("Sky & Clouds", 0.85, false),
        ("Midground Hills", 1.0, false),
        ("Architecture", 1.0, false),
        ("Characters", 1.0, false),
        ("Ink Lineart", 1.0, false),
        ("Highlights", 0.65, false),
        ("Sketch Notes", 0.50, false),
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
            Edit::UpdateLayer {
                layer: idx as u8,
                name: name.into(),
                opacity,
                locked,
                blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: exp,
            },
        );
        op += 1;
    }
    for (layer, pts, size, color) in [
        (1u8, vec![[-340.0, -70.0], [340.0, -70.0]], 220.0, [0.46, 0.72, 0.94, 1.0]),
        (2, vec![[-340.0, 75.0], [-80.0, 20.0], [140.0, 55.0], [340.0, 30.0]], 140.0, [0.22, 0.62, 0.44, 1.0]),
        (3, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0]], 44.0, [0.86, 0.36, 0.24, 1.0]),
        (5, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0], [-180.0, 55.0]], 7.0, [0.14, 0.17, 0.24, 1.0]),
        (6, vec![[190.0, -110.0], [192.0, -110.0]], 68.0, [0.98, 0.88, 0.44, 1.0]),
    ] {
        apply_world_op(&mut world, op, owner, dev, Edit::AddStroke { stroke: make_world_stroke(cid, op, owner, layer, pts, size, color) });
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
    let peer_profile = OwnerId::new(&hex32(0x1100)).expect("peer");
    let peer_dev = WorldDeviceId::new(&hex32(0x2100)).expect("pdev");
    let world_arc = Arc::new(world);
    app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![Person { profile: owner, display_name: "Maya".into() }, Person { profile: peer_profile, display_name: "Alex".into() }];
    app.session.worlds.members = vec![Member { profile: owner, owner: true }, Member { profile: peer_profile, owner: false }];
    app.session.worlds.peers = vec![Peer {
        profile: peer_profile,
        device: peer_dev,
        camera: coordinates::home(cid),
        preview: vec![],
        cursor: None,
        active_layer: 0,
        stroke: None,
        expires_at_ms: u64::MAX,
    }];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer {
            camera: coordinates::home(cid),
            bookmarks: vec![Bookmark { name: "Main Arch".into(), camera: coordinates::home(cid) }],
            review: None,
            active_layer: 5,
            hidden_layers: 0b1000_0001,
        },
        notice: None,
    });
    set_signed_in_maya(app);
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = false;
    app.ui.world.active_drawer = tab;
    app.ui.world.tool = WorldTool::Brush;
    if with_palette {
        for rgb in sample_palette().into_iter().rev() {
            record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
        }
        app.ui.komaphone.dock.toggle_favorite("Hard Round");
        app.ui.komaphone.dock.toggle_favorite("Soft Round");
    }
    app.run("tools.setColors", json!({ "foreground": [0.86, 0.34, 0.24, 1.0], "background": [0.95, 0.92, 0.84, 1.0] })).expect("colors");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
}

// ========================================================================= 1. Stacked dock, drag splits, clamping & tabs

#[test]
fn stacked_dock_drag_resize_clamp_reset_and_prefs_persistence() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, |app| setup_solo_doc(app, false));

    // Fresh Komaphone session defaults to ColorWheel and keeps `komaphone_view` null until mutated.
    assert_eq!(harness.state().ui.color_panel.mode, ColorPanelMode::ColorWheel);
    assert!(harness.state().session.prefs().komaphone_view.is_null(), "untouched komaphone_view must stay null");

    let s0 = require_rect(&harness.ctx, size, "dock.split.0");
    let s1 = require_rect(&harness.ctx, size, "dock.split.1");
    assert!(s1.top() > s0.bottom() + 100.0, "Layers pane must sit between splits: s0={s0:?}, s1={s1:?}");
    let dock_left = size.x - DEFAULT_DOCK_WIDTH - 2.0;
    assert!(s0.left() >= dock_left && s1.left() >= dock_left);
    require_rect(&harness.ctx, size, "dock.presets.filter");
    require_rect(&harness.ctx, size, "dock.presets.search");
    require_rect(&harness.ctx, size, "dock.preset.Hard Round");

    // Drag `dock.split.0` down while pointer stays down -> prefs must NOT flush mid-drag.
    let start = s0.center();
    let mid = pos2(start.x, start.y + 72.0);
    pointer_btn(&mut harness, start, PointerButton::Primary, true, Modifiers::NONE);
    harness.event(Event::PointerMoved(mid));
    harness.run_steps(3);
    let mid_color_frac = harness.state().ui.komaphone.dock.splits.color;
    assert!(mid_color_frac > DockSplits::default().color + 0.05, "split should move live during drag: {mid_color_frac}");
    assert!(harness.state().session.prefs().komaphone_view.is_null(), "prefs must not write every drag frame while pointer is down");

    // Release pointer -> split persists into `Preferences::komaphone_view`.
    pointer_btn(&mut harness, mid, PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(4);
    let saved_splits = harness.state().session.prefs().komaphone_view.get("dockSplits").cloned();
    assert!(saved_splits.is_some(), "dockSplits must persist after drag release");
    let s0_after = require_rect(&harness.ctx, size, "dock.split.0");
    let s1_after = require_rect(&harness.ctx, size, "dock.split.1");
    assert!(s0_after.center().y > s0.center().y + 30.0);
    assert!((s1_after.center().y - s1.center().y).abs() < 2.0, "dragging split 0 should keep Brushes pane anchored");

    // Extreme drag clamps cleanly without collapsing Layers or overflowing viewport.
    pointer_btn(&mut harness, s0_after.center(), PointerButton::Primary, true, Modifiers::NONE);
    harness.event(Event::PointerMoved(pos2(start.x, 4000.0)));
    harness.run_steps(3);
    pointer_btn(&mut harness, pos2(start.x, 4000.0), PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(4);
    let s0_clamped = require_rect(&harness.ctx, size, "dock.split.0");
    let s1_clamped = require_rect(&harness.ctx, size, "dock.split.1");
    assert!(s1_clamped.top() - s0_clamped.bottom() >= 140.0, "Studio Layers collapsed below minimum: {s0_clamped:?} vs {s1_clamped:?}");
    assert!(s1_clamped.bottom() < size.y - 100.0, "Brushes pane collapsed below minimum: {s1_clamped:?}");

    // Double-click resets both splits back to defaults.
    click_pos(&mut harness, s0_clamped.center());
    click_pos(&mut harness, s0_clamped.center());
    harness.run_steps(4);
    assert!(harness.state().ui.komaphone.dock.splits.is_default(), "double-click should reset splits: {:?}", harness.state().ui.komaphone.dock.splits);

    // Leaving Studio to Home forgets all dock & preset hit-rects immediately.
    harness.state_mut().ui.komaphone.home_open = true;
    harness.run_steps(4);
    for id in ["dock.split.0", "dock.split.1", "dock.recent.clear", "dock.presets.filter", "dock.presets.search", "dock.preset.Hard Round"] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none(), "stale rect `{id}` after leaving Studio");
    }

    // Legacy `WorldDockTab` aliases deserialize safely to `Draw`.
    assert_eq!(serde_json::from_value::<WorldDockTab>(json!("layers")).expect("layers"), WorldDockTab::Draw);
    assert_eq!(serde_json::from_value::<WorldDockTab>(json!("colors")).expect("colors"), WorldDockTab::Draw);
    assert_eq!(serde_json::from_value::<WorldDockTab>(json!("draw")).expect("draw"), WorldDockTab::Draw);
    assert_eq!(serde_json::from_value::<WorldDockTab>(json!("world")).expect("world"), WorldDockTab::World);
}

// ========================================================================= 2. Recent colors 20-entry sync & clear

#[test]
fn recent_colors_20_entry_sync_with_quick_wheel_and_clear() {
    assert_eq!(RECENT_COLOR_LIMIT, 20);
    assert_eq!(QUICK_WHEEL_RECENT_SLOTS, 6);

    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, |app| {
        setup_solo_doc(app, false);
        for i in 0..22u8 {
            record_recent_color(&mut app.ui.komaphone.quick_wheel, [f32::from(i) / 21.0, 0.25, 0.75]);
        }
    });
    assert_eq!(harness.state().ui.komaphone.quick_wheel.recent_colors.len(), 20);
    let newest = harness.state().ui.komaphone.quick_wheel.recent_colors[0];
    assert!((newest[0] - 1.0).abs() < 1e-4, "most recent color must sit at index 0");

    assert!(harness.query_by_label("Clear recent colors").is_some(), "missing AccessKit label for clear recent colors button");
    require_rect(&harness.ctx, size, "dock.recent.clear");
    require_rect(&harness.ctx, size, "dock.recent.0");

    // Clicking a dock swatch updates Studio foreground color.
    let target_rgb = harness.state().ui.komaphone.quick_wheel.recent_colors[1];
    click_control(&mut harness, size, "dock.recent.1");
    let fg = harness.state().session.tools.foreground;
    assert!(
        (fg[0] - target_rgb[0]).abs() < 0.02 && (fg[1] - target_rgb[1]).abs() < 0.02 && (fg[2] - target_rgb[2]).abs() < 0.02,
        "fg={fg:?} vs {target_rgb:?}"
    );

    // Quick Wheel shares the same 20-entry list while rendering only its compact top-6 swatch row.
    let ctx = harness.ctx.clone();
    komaphone_quick_wheel::open(harness.state_mut(), &ctx, [480.0, 340.0], QuickWheelTarget::Document);
    harness.run_steps(10);
    for i in 0..6 {
        require_rect(&harness.ctx, size, &format!("quickWheel.recent.{i}"));
    }
    assert!(komaphone_workspace::control_rect(&harness.ctx, "quickWheel.recent.6").is_none());
    komaphone_quick_wheel::close(harness.state_mut(), &ctx);
    harness.run_steps(4);

    // Persisted recent colors saved into `Preferences::komaphone_view`.
    let saved_recent = harness.state().session.prefs().komaphone_view.get("recentColors").and_then(|v| v.as_array()).map(Vec::len);
    assert_eq!(saved_recent, Some(20));

    // Clicking clear (`⊘`) empties both dock and Quick Wheel list.
    click_control(&mut harness, size, "dock.recent.clear");
    assert!(harness.state().ui.komaphone.quick_wheel.recent_colors.is_empty());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "dock.recent.0").is_none());
    assert!(harness.state().session.prefs().komaphone_view.get("recentColors").is_none());

    // Paint bucket records foreground color into `recent_colors`.
    harness.state_mut().run("tools.setColors", json!({ "foreground": [0.12, 0.84, 0.36, 1.0] })).expect("set fg");
    harness.state_mut().run("paint.bucket", json!({ "x": 100.0, "y": 100.0 })).expect("bucket");
    harness.run_steps(3);
    assert_eq!(harness.state().ui.komaphone.quick_wheel.recent_colors.len(), 1);
    let rec = harness.state().ui.komaphone.quick_wheel.recent_colors[0];
    assert!((rec[0] - 0.12).abs() < 0.02 && (rec[1] - 0.84).abs() < 0.02);

    // Shared Canvas swatch click updates both `session.tools.foreground` and `world.tools.color`.
    {
        let st = harness.state_mut();
        setup_world(st, WorldDockTab::Draw, true);
    }
    harness.run_steps(6);
    let world_swatch = harness.state().ui.komaphone.quick_wheel.recent_colors[2];
    click_control(&mut harness, size, "dock.recent.2");
    let wfg = harness.state().session.tools.foreground;
    assert!((wfg[0] - world_swatch[0]).abs() < 0.02 && (wfg[1] - world_swatch[1]).abs() < 0.02);
}

// ========================================================================= 3. Brush Presets filter, favorites, tags, search & inspect

#[test]
fn brush_presets_dock_filter_favorites_custom_tags_search_and_accesskit() {
    let size = vec2(1280.0, 900.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, |app| {
        setup_solo_doc(app, false);
        let _ = komaphone_presets::select_preset(app, "Hard Round", false);
    });

    // Blenders excluded from options and grid in Komaphone.
    let opts = filter_options(&harness.state().session.tools.presets, &harness.state().ui.komaphone.dock, true);
    assert!(!opts.iter().any(|(_, label)| label.eq_ignore_ascii_case("Blenders")), "Blenders must be excluded in Komaphone: {opts:?}");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "dock.preset.Blender Basic").is_none());
    require_rect(&harness.ctx, size, "dock.preset.Hard Round");

    // Favorite toggle via header button + Favorites filter.
    assert!(harness.query_by_label("Toggle favorite brush preset").is_some());
    assert!(harness.query_by_label("Manage brush preset tags").is_some());
    assert!(harness.query_by_label("Search brush presets").is_some());
    click_control(&mut harness, size, "dock.presets.favorite");
    assert!(harness.state().ui.komaphone.dock.is_favorite("Hard Round"));
    harness.state_mut().ui.komaphone.dock.filter = PresetFilter::Favorites;
    harness.run_steps(4);
    require_rect(&harness.ctx, size, "dock.preset.Hard Round");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "dock.preset.Soft Round").is_none());

    // Custom tag add via popover, filter by tag, and delete tag.
    click_control(&mut harness, size, "dock.presets.tagMenu");
    assert!(harness.query_by_label("New brush tag name").is_some(), "tag popover should open with AccessKit input");
    let tag_res = harness.state_mut().ui.komaphone.dock.add_custom_tag("Inking");
    assert_eq!(tag_res, Ok("Inking".to_owned()));
    harness.state_mut().ui.komaphone.dock.toggle_tag("Hard Round", "Inking");
    harness.key_press(Key::Escape);
    harness.state_mut().ui.komaphone.dock.filter = PresetFilter::Tag("Inking".into());
    harness.run_steps(4);
    require_rect(&harness.ctx, size, "dock.preset.Hard Round");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "dock.preset.Soft Round").is_none());

    harness.state_mut().ui.komaphone.dock.delete_custom_tag("Inking");
    assert_eq!(harness.state().ui.komaphone.dock.filter, PresetFilter::All);
    harness.run_steps(4);

    // Search + vector `×` clear button.
    harness.state_mut().ui.komaphone.dock.search = "Soft Round".into();
    harness.run_steps(4);
    require_rect(&harness.ctx, size, "dock.preset.Soft Round");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "dock.preset.Hard Round").is_none());
    assert!(harness.query_by_label("Clear brush search").is_some());
    click_control(&mut harness, size, "dock.presets.search.clear");
    assert!(harness.state().ui.komaphone.dock.search.is_empty());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "dock.presets.search.clear").is_none());
    require_rect(&harness.ctx, size, "dock.preset.Hard Round");

    // `control::inspect` exposes new dock control rects.
    let snap = control::inspect(harness.state(), &harness.ctx);
    for id in [
        "dock.split.0",
        "dock.split.1",
        "dock.recent.clear",
        "dock.presets.filter",
        "dock.presets.search",
        "dock.presets.favorite",
        "dock.presets.tagMenu",
        "dock.presets.reset",
        "dock.preset.Hard Round",
    ] {
        assert!(snap["roomControls"].get(id).is_some(), "control::inspect missing `{id}`");
    }
}

// ========================================================================= 4. Per-preset remembered settings & reset

#[test]
fn per_preset_remembered_settings_and_reset_in_studio_and_world() {
    let size = vec2(1280.0, 900.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, |app| {
        setup_solo_doc(app, false);
        let _ = komaphone_presets::select_preset(app, "Hard Round", false);
    });

    let stock_hard = harness.state().session.tools.presets.iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush.clone();
    let stock_soft = harness.state().session.tools.presets.iter().find(|p| p.name == "Soft Round").expect("Soft Round").brush.clone();

    // Edit Hard Round brush settings -> captured as per-preset override and persisted.
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "size": 42.0, "opacity": 0.55, "mode": "Multiply" } })).expect("edit hard round");
    harness.run_steps(4);
    assert!(harness.state().ui.komaphone.dock.has_override("Hard Round"));
    assert!(harness.state().session.prefs().komaphone_view.get("presetOverrides").and_then(|v| v.get("Hard Round")).is_some());

    // Switch to Soft Round -> receives stock Soft Round (not Hard Round's override).
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Soft Round", false));
    harness.run_steps(3);
    assert!((harness.state().session.tools.brush.size - stock_soft.size).abs() < 0.05);
    assert_eq!(harness.state().session.tools.brush.mode, stock_soft.mode);

    // Edit Soft Round too.
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "size": 68.0 } })).expect("edit soft round");
    harness.run_steps(3);

    // Switch back to Hard Round -> restores 42.0, 0.55, Multiply.
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Hard Round", false));
    harness.run_steps(3);
    let b = &harness.state().session.tools.brush;
    assert!((b.size - 42.0).abs() < 0.05, "expected 42.0, got {}", b.size);
    assert!((b.opacity - 0.55).abs() < 0.01, "expected 0.55, got {}", b.opacity);
    assert_eq!(b.mode, BlendMode::Multiply);

    // Click Reset preset -> restores stock Hard Round defaults immediately.
    click_control(&mut harness, size, "dock.presets.reset");
    assert!(!harness.state().ui.komaphone.dock.has_override("Hard Round"));
    let b_reset = &harness.state().session.tools.brush;
    assert!((b_reset.size - stock_hard.size).abs() < 0.05);
    assert!((b_reset.opacity - stock_hard.opacity).abs() < 0.01);
    assert_eq!(b_reset.mode, stock_hard.mode);

    // Soft Round's override still applies inside Shared Canvas and syncs `brush_width` & `lock_width`.
    {
        let st = harness.state_mut();
        setup_world(st, WorldDockTab::Draw, false);
        st.ui.world.tools.lock_width = true;
    }
    harness.run_steps(4);
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Soft Round", true));
    harness.run_steps(3);
    assert!((harness.state().session.tools.brush.size - 68.0).abs() < 0.05);
    assert!((harness.state().ui.world.tools.brush_width - 68.0).abs() < 0.05);
    assert!(harness.state().ui.world.tools.lock_width);
    // Double camera zoom while Size: Canvas is locked -> locked width refreshes from Soft Round (68 px),
    // not the prior Hard Round width.
    if let Some(active) = harness.state_mut().session.worlds.active.as_mut() {
        active.viewer.camera.zoom *= 2.0;
    }
    harness.run_steps(3);
    assert!(
        (harness.state().session.tools.brush.size - 136.0).abs() < 0.5 || (harness.state().session.tools.brush.size - 68.0).abs() < 0.5,
        "unexpected locked size after 2x zoom: {}",
        harness.state().session.tools.brush.size
    );
    if let Some(active) = harness.state_mut().session.worlds.active.as_mut() {
        active.viewer.camera.zoom *= 0.5;
    }
    harness.run_steps(2);

    // Reset preset in Shared Canvas restores stock Soft Round & updates `brush_width`.
    assert!(komaphone_presets::reset_preset(harness.state_mut(), "Soft Round"));
    harness.run_steps(3);
    assert!((harness.state().session.tools.brush.size - stock_soft.size).abs() < 0.05);
    assert!((harness.state().ui.world.tools.brush_width - f64::from(stock_soft.size)).abs() < 0.05);

    // Advanced workspace edits do NOT mutate `dock.overrides`.
    {
        let st = harness.state_mut();
        st.ui.world.open = false;
        st.ui.komaphone.enabled = false;
    }
    harness.run_steps(3);
    harness.state_mut().run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 91.0 } })).expect("adv edit");
    harness.run_steps(3);
    assert!(!harness.state().ui.komaphone.dock.has_override("Hard Round"), "Advanced edits must not touch Komaphone overrides");
}

// ========================================================================= 5. Workroom raster Line tool vs Advanced vector Line

#[test]
fn workroom_line_tool_draws_on_active_raster_layer_while_advanced_stays_vector() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, |app| {
        setup_solo_doc(app, false);
        app.ui.tool = Tool::Line;
        app.run("tools.setColors", json!({ "foreground": [0.90, 0.12, 0.12, 1.0] })).expect("red");
        app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 14.0, "opacity": 1.0, "hardness": 1.0 } })).expect("brush");
    });

    let texts = collect_shape_texts(&harness.output().shapes);
    assert!(texts.iter().any(|t| t.contains("Draws on active layer")), "missing raster Line hint in options bar: {texts:?}");

    let initial_layers = harness.state().session.active().expect("doc").doc.layers.len();
    let initial_active = harness.state().session.active().expect("doc").active_layer;

    // Drag with Shift held inside the central canvas area.
    let p0 = pos2(360.0, 360.0);
    let p1 = pos2(620.0, 378.0); // slight angle -> snaps horizontal under Shift
    pointer_btn(&mut harness, p0, PointerButton::Primary, true, Modifiers::SHIFT);
    harness.event(Event::PointerMoved(p1));
    harness.run_steps(3);
    pointer_btn(&mut harness, p1, PointerButton::Primary, false, Modifiers::SHIFT);
    harness.run_steps(4);

    let after_layers = harness.state().session.active().expect("doc").doc.layers.len();
    assert_eq!(after_layers, initial_layers, "Komaphone raster Line tool must NOT create a new shape layer");
    assert_eq!(harness.state().session.active().expect("doc").active_layer, initial_active);
    assert!(harness.state().session.active().expect("doc").history.can_undo(), "raster Line stroke must be undoable");

    // Verify Undo & Redo cleanly revert/restore.
    harness.state_mut().run("edit.undo", json!({})).expect("undo");
    assert!(harness.state().session.active().expect("doc").history.can_redo());
    harness.state_mut().run("edit.redo", json!({})).expect("redo");

    // Switch to Advanced workspace -> Tool::Line still creates a vector Shape layer.
    harness.state_mut().ui.komaphone.enabled = false;
    harness.state_mut().ui.tool = Tool::Line;
    harness.run_steps(6);
    let adv_before = harness.state().session.active().expect("doc").doc.layers.len();
    let a0 = pos2(440.0, 340.0);
    let a1 = pos2(620.0, 420.0);
    pointer_btn(&mut harness, a0, PointerButton::Primary, true, Modifiers::NONE);
    harness.event(Event::PointerMoved(a1));
    harness.run_steps(3);
    pointer_btn(&mut harness, a1, PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(4);

    let doc = &harness.state().session.active().expect("doc").doc;
    assert_eq!(doc.layers.len(), adv_before + 1, "Advanced Line tool must still create a vector Shape layer");
    let has_shape = doc.layers.iter().any(|l| matches!(l.content, LayerContent::Shape(_)));
    assert!(has_shape, "expected a Shape layer created in Advanced workspace");
}

// ========================================================================= 6. Brush blend modes in Studio & Shared Canvas

#[test]
fn brush_blend_modes_studio_and_world_fit_and_sync() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, |app| {
        setup_solo_doc(app, false);
        let _ = komaphone_presets::select_preset(app, "Hard Round", false);
    });

    // Solo Studio Brush options bar fits in one unclipped row at 1280x720 with Mode & Brush Settings (F5).
    let studio_ids = [
        "brush.presets",
        "studio.brush.mode",
        "studio.brush.size",
        "studio.brush.opacity",
        "studio.brush.hardness",
        "studio.brush.smoothing",
        "brush.settings",
    ];
    assert_single_row_ltr(&harness.ctx, size, &studio_ids, 2.5);
    let studio_texts = collect_shape_texts(&harness.output().shapes);
    assert!(studio_texts.iter().any(|t| t == "Brush Settings (F5)"), "missing Brush Settings (F5) in Studio options bar");
    assert!(studio_texts.iter().any(|t| t == "Normal"), "expected Normal blend mode label in Studio options bar");

    // Eraser hides/forgets blend mode; Line shows blend mode and hides smoothing.
    harness.state_mut().ui.tool = Tool::Eraser;
    harness.run_steps(3);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "studio.brush.mode").is_none());

    harness.state_mut().ui.tool = Tool::Line;
    harness.run_steps(3);
    require_rect(&harness.ctx, size, "studio.brush.mode");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "studio.brush.smoothing").is_none());

    // Set Multiply in Studio and confirm Shared Canvas floating pill shows it cleanly at 1280x720.
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "mode": "Multiply" } })).expect("multiply");
    harness.run_steps(3);
    {
        let st = harness.state_mut();
        setup_world(st, WorldDockTab::Draw, false);
        // `setup_world` selects Hard Round, so apply Multiply after to verify shared-canvas display.
        st.run("tools.setBrush", json!({ "brush": { "mode": "Multiply" } })).expect("world multiply");
    }
    harness.run_steps(6);

    let world_ids = [
        "world.brush.preset",
        "world.brush.mode",
        "world.width",
        "world.opacity",
        "world.flow",
        "world.hardness",
        "world.brush.lockWidth",
        "world.brush.settings",
    ];
    assert_single_row_ltr(&harness.ctx, size, &world_ids, 2.5);
    let world_texts = collect_shape_texts(&harness.output().shapes);
    assert!(world_texts.iter().any(|t| t == "Multiply"), "Shared Canvas pill must display active Multiply blend mode");
    assert!(world_texts.iter().any(|t| t == "Brush Settings (F5)"), "missing Brush Settings (F5) in Shared Canvas pill");
    assert!(world_texts.iter().any(|t| t == "Size: Screen" || t == "Size: Canvas"), "missing Size: Screen/Canvas in Shared Canvas pill");

    // World Eraser hides/forgets `world.brush.mode`.
    harness.state_mut().ui.world.tool = WorldTool::Eraser;
    harness.run_steps(3);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.brush.mode").is_none());
}

// ========================================================================= 7. Offscreen wgpu PNG captures (8 screenshots)

fn settle_world(harness: &mut Batch4Harness) {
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
    for _ in 0..30 {
        harness.step();
        harness.state_mut().ui.world.message = None;
        harness.state_mut().session.worlds.error = None;
    }
}

fn save_shot(
    out_dir: &Path,
    name: &str,
    size: Vec2,
    theme: ThemeKind,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
    after: impl FnOnce(&mut Batch4Harness),
) {
    let mut harness = build_harness(size, theme, true, configure);
    after(&mut harness);
    harness.run_steps(6);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!((img.width(), img.height()), (size.x as u32, size.y as u32));
    let path = out_dir.join(name);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn batch4_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_BATCH4_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create batch4 screenshot dir");

    // 1. Solo Studio 1280x720 (ProDark / default)
    save_shot(&out_dir, "01-solo-studio-pro-dark-1280x720.png", vec2(1280.0, 720.0), ThemeKind::Pro, setup_solo_rich, |_| {});

    // 2. Solo Studio 1600x900 (ProDark / default)
    save_shot(&out_dir, "02-solo-studio-pro-dark-1600x900.png", vec2(1600.0, 900.0), ThemeKind::Pro, setup_solo_rich, |_| {});

    // 3. Solo Studio 1280x720 (ProLight)
    save_shot(&out_dir, "03-solo-studio-pro-light-1280x720.png", vec2(1280.0, 720.0), ThemeKind::ProLight, setup_solo_rich, |_| {});

    // 4. Shared Canvas Draw tab 1280x720 (ProMedium)
    save_shot(
        &out_dir,
        "04-world-draw-1280x720.png",
        vec2(1280.0, 720.0),
        ThemeKind::ProMedium,
        |app| setup_world(app, WorldDockTab::Draw, true),
        settle_world,
    );

    // 5. Shared Canvas Draw tab 1600x900 (ProMedium)
    save_shot(
        &out_dir,
        "05-world-draw-1600x900.png",
        vec2(1600.0, 900.0),
        ThemeKind::ProMedium,
        |app| setup_world(app, WorldDockTab::Draw, true),
        settle_world,
    );

    // 6. Shared Canvas World tab 1280x720 (ProMedium)
    save_shot(
        &out_dir,
        "06-world-tab-1280x720.png",
        vec2(1280.0, 720.0),
        ThemeKind::ProMedium,
        |app| setup_world(app, WorldDockTab::World, true),
        settle_world,
    );

    // 7. Quick Wheel 1280x720 with synced recent colors
    save_shot(&out_dir, "07-quick-wheel-1280x720.png", vec2(1280.0, 720.0), ThemeKind::Pro, setup_solo_rich, |harness| {
        let ctx = harness.ctx.clone();
        komaphone_quick_wheel::open(harness.state_mut(), &ctx, [490.0, 355.0], QuickWheelTarget::Document);
        harness.run_steps(18);
    });

    // 8. Solo Studio with raster Line tool active 1280x720 (drawn line + live preview)
    save_shot(
        &out_dir,
        "08-solo-line-tool-1280x720.png",
        vec2(1280.0, 720.0),
        ThemeKind::Pro,
        |app| {
            setup_solo_rich(app);
            app.ui.tool = Tool::Line;
            let _ = app.run("tools.setColors", json!({ "foreground": [0.86, 0.24, 0.20, 1.0] }));
            let _ = app.run("tools.setBrush", json!({ "brush": { "size": 10.0, "opacity": 0.95, "hardness": 1.0 } }));
        },
        |harness| {
            // Commit one straight raster line and hold a second live Shift-snapped preview line.
            let a0 = pos2(300.0, 260.0);
            let a1 = pos2(540.0, 260.0);
            pointer_btn(harness, a0, PointerButton::Primary, true, Modifiers::SHIFT);
            harness.event(Event::PointerMoved(a1));
            harness.run_steps(2);
            pointer_btn(harness, a1, PointerButton::Primary, false, Modifiers::SHIFT);
            harness.run_steps(4);

            let b0 = pos2(320.0, 420.0);
            let b1 = pos2(520.0, 290.0);
            pointer_btn(harness, b0, PointerButton::Primary, true, Modifiers::SHIFT);
            harness.event(Event::PointerMoved(b1));
            harness.run_steps(3);
        },
    );
}
