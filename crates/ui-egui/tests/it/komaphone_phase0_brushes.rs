//! Phase 0 Brush Presets UI integration tests & opt-in offscreen wgpu PNG captures:
//! - `UDB-11` & `RSUP-11`: Top-pinned Search bar above the Brush Presets scroll grid, 3 wider
//!   columns with start-of-name labels so multi-word preset families remain distinguishable,
//!   clean top-scroll caption hygiene (no dangling/sliced captions), and consistent behavior
//!   across Solo Studio, Shared Canvas dock, and floating brush picker popover.
//! - `TBF-03-SKIP (Option B)`: All 11 per-preset override fields persist across switches, visible
//!   theme-Token `Mod` badge + override tooltip in dark & light themes, visible `Reset` action
//!   (dock header pill, floating picker pill, tile context menu, Reset All Modified), and clean
//!   badge clearing on Reset or manual return to defaults.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, Rect, Shape, TouchPhase, Vec2, pos2, vec2};
use photocraft_color::BlendMode;
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::{DeviceId, Participant, ParticipantId};
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Person},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_dock::{DEFAULT_DOCK_WIDTH, PRESET_GRID_COLS};
use photocraft_ui_egui::komaphone_presets::{self, PresetOverride};
use photocraft_ui_egui::komaphone_quick_wheel::record_recent_color;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::theme::{ThemeKind, Tokens};
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Phase0Harness = egui_kittest::Harness<'static, PhotocraftApp>;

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

fn build_harness(size: Vec2, theme: ThemeKind, wgpu: bool, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> Phase0Harness {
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

fn pointer_btn(harness: &mut Phase0Harness, pos: Pos2, button: PointerButton, pressed: bool) {
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE });
    harness.step();
}

fn click_pos(harness: &mut Phase0Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true);
    pointer_btn(harness, pos, PointerButton::Primary, false);
}

fn click_control(harness: &mut Phase0Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let r = require_rect(&harness.ctx, size, id);
    click_pos(harness, r.center());
    harness.run_steps(4);
}

fn wheel_points(harness: &mut Phase0Harness, at: Pos2, delta_y: f32) {
    harness.event(Event::PointerMoved(at));
    harness.step();
    harness.event(Event::MouseWheel {
        source: MouseWheelSource::Unknown,
        unit: MouseWheelUnit::Point,
        delta: vec2(0.0, delta_y),
        phase: TouchPhase::Move,
        modifiers: Modifiers::NONE,
    });
    harness.run_steps(4);
}

fn collect_visible_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect, Rect)> {
    fn visit(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
        match shape {
            Shape::Text(text) => {
                let bounds = text.visual_bounding_rect();
                if bounds.intersect(clip).is_positive() {
                    out.push((text.galley.text().to_owned(), bounds, clip));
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

fn setup_solo_doc(app: &mut PhotocraftApp) {
    app.run("file.new", json!({ "width": 960, "height": 640, "background": "white" })).expect("new doc");
    set_signed_in_maya(app);
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.tool = Tool::Brush;
    for rgb in [[0.86, 0.34, 0.24], [0.22, 0.62, 0.44], [0.24, 0.48, 0.88]] {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.ui.komaphone.dock.toggle_favorite("Hard Round");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
}

fn setup_world(app: &mut PhotocraftApp) {
    let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2000)).expect("dev");
    let cid = CanvasId::new(&hex32(0xB001)).expect("cid");
    let mut world = WorldState::new(cid, owner, "Meadow Canvas".into()).expect("world");
    for (op, (layer, pts, size, color)) in (1u128..).zip([
        (1u8, vec![[-340.0, -70.0], [340.0, -70.0]], 220.0, [0.46, 0.72, 0.94, 1.0]),
        (2, vec![[-340.0, 75.0], [-80.0, 20.0], [140.0, 55.0], [340.0, 30.0]], 140.0, [0.22, 0.62, 0.44, 1.0]),
        (3, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0]], 44.0, [0.86, 0.36, 0.24, 1.0]),
        (5, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0], [-180.0, 55.0]], 7.0, [0.14, 0.17, 0.24, 1.0]),
        (6, vec![[190.0, -110.0], [192.0, -110.0]], 68.0, [0.98, 0.88, 0.44, 1.0]),
    ]) {
        apply_world_op(&mut world, op, owner, dev, Edit::AddStroke { stroke: make_world_stroke(cid, op, owner, layer, pts, size, color) });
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
    app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![Person { profile: owner, display_name: "Maya".into() }];
    app.session.worlds.members = vec![Member { profile: owner, owner: true }];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer {
            camera: coordinates::home(cid),
            bookmarks: vec![Bookmark { name: "Overview".into(), camera: coordinates::home(cid) }],
            review: None,
            active_layer: 3,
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
    for rgb in [[0.86, 0.34, 0.24], [0.22, 0.62, 0.44], [0.95, 0.78, 0.28], [0.24, 0.48, 0.88]] {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.ui.komaphone.dock.toggle_favorite("Hard Round");
    app.run("tools.setColors", json!({ "foreground": [0.86, 0.34, 0.24, 1.0], "background": [0.95, 0.92, 0.84, 1.0] })).expect("colors");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
}

#[test]
fn udb11_top_search_3col_grid_and_no_dangling_top_scroll_captions() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, setup_world);

    // 1. Search and Filter are pinned at the TOP above the Brush Presets scroll grid.
    let search_before = require_rect(&harness.ctx, size, "dock.presets.search");
    let filter_before = require_rect(&harness.ctx, size, "dock.presets.filter");
    let first_tile = require_rect(&harness.ctx, size, "dock.preset.Hard Round");
    assert!(search_before.bottom() <= first_tile.top(), "UDB-11: search ({search_before:?}) must be pinned above first preset tile ({first_tile:?})");
    assert!(filter_before.bottom() <= first_tile.top(), "UDB-11: filter ({filter_before:?}) must be pinned above first preset tile ({first_tile:?})");

    // 2. RSUP-11: 3 wider columns on row 0 (~79 pt wide inside 270 pt dock), 4th preset wraps
    // onto row 1, and zero tiles overflow the right dock bounds.
    let dock_left = size.x - DEFAULT_DOCK_WIDTH;
    let first_six: Vec<String> =
        harness.state().session.tools.presets.iter().filter(|p| p.group != "Blenders" && p.brush.smudge.is_none()).take(6).map(|p| p.name.clone()).collect();
    let row0_rects: Vec<Rect> = first_six[..PRESET_GRID_COLS].iter().map(|n| require_rect(&harness.ctx, size, &format!("dock.preset.{n}"))).collect();
    let row1_first = require_rect(&harness.ctx, size, &format!("dock.preset.{}", first_six[PRESET_GRID_COLS]));
    assert_eq!(row0_rects.len(), 3);
    for r in &row0_rects {
        assert!((r.width() - 79.0).abs() <= 1.5, "RSUP-11: expected wider 3-col tile (~79 pt), got {r:?}");
        assert!((r.top() - row0_rects[0].top()).abs() <= 0.5, "row 0 tiles must stay aligned: {row0_rects:?}");
        assert!(r.left() >= dock_left && r.right() <= size.x, "tile overflowed right dock: {r:?}");
    }
    for pair in row0_rects.windows(2) {
        assert!(pair[0].right() < pair[1].left(), "row 0 tiles must not overlap: {row0_rects:?}");
    }
    assert!(row1_first.top() > row0_rects[0].bottom(), "4th preset must wrap onto row 1: {row1_first:?} vs {row0_rects:?}");
    assert!((row1_first.left() - row0_rects[0].left()).abs() <= 0.5, "row 1 col 0 must align with row 0 col 0");

    // 2b. Multi-word preset families remain clearly distinguishable in 3 wider columns.
    let mut assert_family_distinguishable = |query: &str, names: &[&str]| {
        harness.state_mut().ui.komaphone.dock.search = query.into();
        harness.run_steps(4);
        let visible_texts = collect_visible_text_rects(&harness.output().shapes);
        let captions: Vec<String> = names
            .iter()
            .map(|name| {
                let tile = require_rect(&harness.ctx, size, &format!("dock.preset.{name}"));
                visible_texts
                    .iter()
                    .find(|(_, bounds, _)| tile.intersects(*bounds) && bounds.center().y > tile.center().y)
                    .map(|(text, _, _)| text.clone())
                    .unwrap_or_else(|| panic!("missing caption inside `{name}` tile ({tile:?})"))
            })
            .collect();
        for i in 0..captions.len() {
            for j in (i + 1)..captions.len() {
                assert_ne!(captions[i], captions[j], "RSUP-11: presets `{}` and `{}` collapsed onto identical label `{}`", names[i], names[j], captions[i]);
            }
        }
    };
    assert_family_distinguishable("Halftone", &["Halftone Dots", "Halftone Screen"]);
    assert_family_distinguishable("Watercolor", &["Watercolor Wet Edges", "Watercolor Wash"]);
    assert_family_distinguishable("Hard Round", &["Hard Round", "Hard Round Fine"]);
    click_control(&mut harness, size, "dock.presets.search.clear");
    assert!(harness.state().ui.komaphone.dock.search.is_empty());

    // 3. Fractional mouse-wheel scrolling keeps top Search pinned and produces zero top-sliced captions.
    let grid_hover = pos2(first_tile.center().x, first_tile.bottom() + 8.0);
    for delta_y in [-40.0_f32, -4.0, -18.0, -90.0] {
        wheel_points(&mut harness, grid_hover, delta_y);
        let search_now = require_rect(&harness.ctx, size, "dock.presets.search");
        assert!((search_now.top() - search_before.top()).abs() <= 0.5, "UDB-11: search bar scrolled off ({search_before:?} vs {search_now:?})");

        let dock_left = size.x - DEFAULT_DOCK_WIDTH;
        let grid_top = search_now.bottom() + 2.0;
        for (text, bounds, clip) in collect_visible_text_rects(&harness.output().shapes) {
            if bounds.left() >= dock_left && bounds.bottom() > grid_top && clip.top() >= grid_top - 1.0 {
                assert!(
                    bounds.top() >= clip.top() - 1.5,
                    "UDB-11: top-sliced dangling caption `{text}` (bounds={bounds:?}, clip={clip:?}) after wheel delta {delta_y}"
                );
            }
        }
    }

    // 3b. Clicking or hovering the blank top-sliver area after -44 pt scroll must NOT trigger a
    // phantom select or tooltip for the suppressed scrolled-off row 0 tile.
    let mut sliver_h = build_harness(size, ThemeKind::Pro, false, setup_world);
    assert!(komaphone_presets::select_preset(sliver_h.state_mut(), "Soft Round", false));
    sliver_h.run_steps(4);
    let sliver_search = require_rect(&sliver_h.ctx, size, "dock.presets.search");
    let row0_first = require_rect(&sliver_h.ctx, size, "dock.preset.Hard Round");
    wheel_points(&mut sliver_h, row0_first.center(), -44.0);
    assert!(komaphone_workspace::control_rect(&sliver_h.ctx, "dock.preset.Hard Round").is_none());
    let blank_strip_pt = pos2(row0_first.center().x, sliver_search.bottom() + 6.0);
    click_pos(&mut sliver_h, blank_strip_pt);
    sliver_h.run_steps(4);
    assert_eq!(
        sliver_h.state().session.tools.current_preset.as_deref(),
        Some("Soft Round"),
        "clicking suppressed top-sliver blank strip must not select hidden Hard Round tile"
    );
    sliver_h.event(Event::PointerMoved(blank_strip_pt));
    for _ in 0..25 {
        sliver_h.step();
    }
    let sliver_texts: Vec<String> = collect_visible_text_rects(&sliver_h.output().shapes).into_iter().map(|(t, _, _)| t).collect();
    assert!(
        !sliver_texts.iter().any(|t| t.starts_with("Hard Round\n")),
        "hovering suppressed top-sliver blank strip must not show hidden tile tooltip: {sliver_texts:?}"
    );

    // 4. Typing "grass" in Search immediately surfaces Grass at the top of the grid; clearing restores full list.
    harness.state_mut().ui.komaphone.dock.search = "grass".into();
    harness.run_steps(4);
    let grass_tile = require_rect(&harness.ctx, size, "dock.preset.Grass");
    assert!(grass_tile.top() >= search_before.bottom(), "Grass match must render cleanly below top search bar");
    assert!(grass_tile.top() <= search_before.bottom() + 18.0, "search change must reset scroll to top: {grass_tile:?} vs {search_before:?}");
    click_control(&mut harness, size, "dock.presets.search.clear");
    assert!(harness.state().ui.komaphone.dock.search.is_empty());
    require_rect(&harness.ctx, size, "dock.preset.Hard Round");

    // 5. Same 3-column layout consistency holds in Solo Studio as well.
    let solo = build_harness(size, ThemeKind::Pro, false, setup_solo_doc);
    let solo_search = require_rect(&solo.ctx, size, "dock.presets.search");
    let solo_tile = require_rect(&solo.ctx, size, "dock.preset.Hard Round");
    assert!(solo_search.bottom() <= solo_tile.top(), "Solo Studio search must also be pinned above grid");
    assert!((solo_tile.width() - 79.0).abs() <= 1.5, "Solo Studio must also use wider 3-col tiles, got {solo_tile:?}");
    let solo_row1 = require_rect(&solo.ctx, size, &format!("dock.preset.{}", first_six[PRESET_GRID_COLS]));
    assert!(solo_row1.top() > solo_tile.bottom(), "Solo Studio 4th preset must wrap onto row 1");
}

#[test]
fn tbf03_option_b_dock_overrides_badge_tooltip_and_reset() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, setup_world);
    let stock_hard = harness.state().session.tools.presets.iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush.clone();

    // Modify Hard Round across Blend Mode, Opacity, Size, Behind, and Smoothing.
    let flipped_smoothing = !stock_hard.smoothing.enabled;
    harness
        .state_mut()
        .run(
            "tools.setBrush",
            json!({
                "brush": {
                    "size": 43.0,
                    "opacity": 0.50,
                    "mode": "ColorBurn",
                    "behind": true,
                    "smoothing": { "enabled": flipped_smoothing, "amount": 0.45 },
                }
            }),
        )
        .expect("modify hard round");
    harness.run_steps(4);

    // Dock shows visible `Mod` tile badge AND expanded labeled `Reset` pill button in header.
    let reset_pill = require_rect(&harness.ctx, size, "dock.presets.reset");
    assert!(reset_pill.width() >= 48.0, "TBF-03-SKIP Opt B: active modified preset must show visible Reset pill, got {reset_pill:?}");
    let texts: Vec<String> = collect_visible_text_rects(&harness.output().shapes).into_iter().map(|(t, _, _)| t).collect();
    assert!(texts.iter().any(|t| t == "Mod"), "TBF-03-SKIP Opt B: modified tile must display visible Mod badge");
    assert!(texts.iter().any(|t| t == "Reset"), "TBF-03-SKIP Opt B: header must display visible Reset label");

    // Hovering modified Hard Round tile shows concrete overrides in tooltip.
    let hard_tile = require_rect(&harness.ctx, size, "dock.preset.Hard Round");
    harness.event(Event::PointerMoved(hard_tile.center()));
    let mut saw_tip = false;
    for _ in 0..35 {
        harness.step();
        let tip_texts: Vec<String> = collect_visible_text_rects(&harness.output().shapes).into_iter().map(|(t, _, _)| t).collect();
        if tip_texts.iter().any(|t| t.contains("Modified:") && t.contains("Color Burn") && t.contains("Behind") && t.contains("50%") && t.contains("43 px")) {
            saw_tip = true;
            break;
        }
    }
    assert!(saw_tip, "hovering modified preset tile must show override summary tooltip");

    // Switch to Soft Round -> Soft Round is clean; Hard Round's override persists and keeps its `Mod` badge.
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Soft Round", true));
    harness.run_steps(4);
    assert!(!harness.state().ui.komaphone.dock.has_override("Soft Round"));
    assert!(harness.state().ui.komaphone.dock.has_override("Hard Round"));
    assert!(!harness.state().session.tools.brush.behind);
    assert_eq!(harness.state().session.tools.brush.mode, BlendMode::Normal);
    let clean_reset = require_rect(&harness.ctx, size, "dock.presets.reset");
    assert!(clean_reset.width() <= 22.0, "clean active preset collapses Reset back to quiet icon");

    // Switch back to Hard Round -> all overrides restored; click Reset pill -> restores all fields & clears badge!
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Hard Round", true));
    harness.run_steps(4);
    assert!(harness.state().session.tools.brush.behind);
    assert_eq!(harness.state().session.tools.brush.mode, BlendMode::ColorBurn);
    assert_eq!(harness.state().session.tools.brush.smoothing.enabled, flipped_smoothing);
    assert!((harness.state().session.tools.brush.smoothing.amount - 0.45).abs() < 0.01);

    click_control(&mut harness, size, "dock.presets.reset");
    assert!(!harness.state().ui.komaphone.dock.has_override("Hard Round"));
    let restored = &harness.state().session.tools.brush;
    assert!((restored.size - stock_hard.size).abs() < 0.05);
    assert!((restored.opacity - stock_hard.opacity).abs() < 0.01);
    assert_eq!(restored.mode, stock_hard.mode);
    assert_eq!(restored.behind, stock_hard.behind);
    assert_eq!(restored.smoothing.enabled, stock_hard.smoothing.enabled);
    assert!((restored.smoothing.amount - stock_hard.smoothing.amount).abs() < 0.01);
    let after_reset_texts: Vec<String> = collect_visible_text_rects(&harness.output().shapes).into_iter().map(|(t, _, _)| t).collect();
    assert!(!after_reset_texts.iter().any(|t| t == "Mod"), "Mod badge must clear after Reset");
}

#[test]
fn tbf03_option_b_floating_picker_reset_and_reset_all_modified() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, ThemeKind::Pro, false, setup_world);

    // Floating Brush Picker popover (`world.brush.preset`) displays `Mod` badge and `brushPicker.reset` pill!
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "size": 52.0, "mode": "Multiply" } })).expect("re-modify");
    harness.run_steps(4);
    click_control(&mut harness, size, "world.brush.preset");
    assert!(harness.state().ui.brush_picker.is_some(), "floating brush picker must open");
    let picker_reset = require_rect(&harness.ctx, size, "brushPicker.reset");
    assert!(picker_reset.width() >= 48.0, "floating brush picker must expose visible Reset pill");
    let snap = control::inspect(harness.state(), &harness.ctx);
    assert!(snap["roomControls"].get("brushPicker.reset").is_some(), "control::inspect must expose brushPicker.reset");
    click_control(&mut harness, size, "brushPicker.reset");
    assert!(!harness.state().ui.komaphone.dock.has_override("Hard Round"), "floating picker Reset must clear override");
    assert_eq!(harness.state().session.tools.brush.mode, BlendMode::Normal);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "brushPicker.reset").is_none());

    // Close floating picker, modify two presets, and test `dock.presets.resetAll` via Tag/Reset popover!
    harness.key_press(egui::Key::Escape);
    harness.run_steps(3);
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "size": 70.0 } })).expect("mod hard");
    harness.run_steps(3);
    assert!(komaphone_presets::select_preset(harness.state_mut(), "Soft Round", true));
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "opacity": 0.4 } })).expect("mod soft");
    harness.run_steps(4);
    assert_eq!(harness.state().ui.komaphone.dock.modified_count(&harness.state().session.tools.presets, true), 2);
    click_control(&mut harness, size, "dock.presets.tagMenu");
    let snap_pop = control::inspect(harness.state(), &harness.ctx);
    assert!(snap_pop["roomControls"].get("dock.presets.resetAll").is_some(), "control::inspect must expose dock.presets.resetAll");
    click_control(&mut harness, size, "dock.presets.resetAll");
    assert_eq!(harness.state().ui.komaphone.dock.modified_count(&harness.state().session.tools.presets, true), 0);
}

fn settle_world(harness: &mut Phase0Harness) {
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

fn save_shot(
    out_dir: &Path,
    name: &str,
    size: Vec2,
    theme: ThemeKind,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
    after: impl FnOnce(&mut Phase0Harness),
) {
    let mut harness = build_harness(size, theme, true, configure);
    after(&mut harness);
    harness.run_steps(6);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!((img.width(), img.height()), (size.x as u32, size.y as u32));
    let path = out_dir.join(name);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

fn setup_world_with_modified_presets(app: &mut PhotocraftApp) {
    setup_world(app);
    // Give both Hard Round (active + favorited) and Soft Round (inactive) realistic overrides.
    app.ui
        .komaphone
        .dock
        .overrides
        .insert("Soft Round".into(), PresetOverride { size: Some(85.0), opacity: Some(0.65), mode: Some(BlendMode::Multiply), ..Default::default() });
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
    let _ = app.run("tools.setBrush", json!({ "brush": { "size": 43.0, "opacity": 0.50, "mode": "ColorBurn", "behind": true } }));
    komaphone_presets::sync_from_session(app);
}

#[test]
fn phase0_brushes_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_PHASE0_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create phase0 screenshot dir");
    let size = vec2(1280.0, 720.0);

    // 1. Dark theme (Pro) — top search bar, 3-col grid, Mod badge on Hard Round & Soft Round, Reset pill visible.
    save_shot(&out_dir, "01-world-dark-modified-before-reset-1280x720.png", size, ThemeKind::Pro, setup_world_with_modified_presets, settle_world);

    // 2. Dark theme (Pro) — after clicking Reset on Hard Round (badge cleared, Reset pill collapsed).
    save_shot(&out_dir, "02-world-dark-after-reset-1280x720.png", size, ThemeKind::Pro, setup_world_with_modified_presets, |h| {
        settle_world(h);
        click_control(h, size, "dock.presets.reset");
        h.run_steps(6);
    });

    // 3. Light theme (ProLight) — top search bar, 3-col grid, Mod badge + Reset pill readability check.
    save_shot(&out_dir, "03-world-light-modified-before-reset-1280x720.png", size, ThemeKind::ProLight, setup_world_with_modified_presets, settle_world);

    // 4. Light theme (ProLight) — after clicking Reset on Hard Round.
    save_shot(&out_dir, "04-world-light-after-reset-1280x720.png", size, ThemeKind::ProLight, setup_world_with_modified_presets, |h| {
        settle_world(h);
        click_control(h, size, "dock.presets.reset");
        h.run_steps(6);
    });

    // 5. Dark theme (Pro) — scrolled partway down in Brush Presets grid (verifying pinned search & clean top clip).
    save_shot(&out_dir, "05-world-dark-scrolled-top-clean-1280x720.png", size, ThemeKind::Pro, setup_world_with_modified_presets, |h| {
        settle_world(h);
        let tile = require_rect(&h.ctx, size, "dock.preset.Hard Round");
        wheel_points(h, tile.center(), -44.0);
        h.run_steps(4);
    });

    // 6. Dark theme (Pro) — floating Brush Picker popover opened from `world.brush.preset` with Mod badge & Reset pill.
    save_shot(&out_dir, "06-world-dark-floating-picker-modified-1280x720.png", size, ThemeKind::Pro, setup_world_with_modified_presets, |h| {
        settle_world(h);
        click_control(h, size, "world.brush.preset");
        h.run_steps(6);
    });

    // 7. Dark theme (Pro) — RSUP-11 showcase with multi-word preset families visible across 3 wider columns
    // (expanded Brush Presets pane via dock splits + Halftone/Watercolor/Hard Round presets).
    save_shot(
        &out_dir,
        "07-rsup11-3col-brush-presets-1280x720.png",
        size,
        ThemeKind::Pro,
        |app| {
            setup_world_with_modified_presets(app);
            // Give Brush Presets extra vertical height and mark Watercolor + Halftone presets as favorites
            // or show Special Effects / Wet Media / General mix via Favorites filter so Halftone...,
            // Watercolor..., and Hard Round... all appear side-by-side in one crisp 1280x720 capture!
            app.ui.komaphone.dock.splits = photocraft_ui_egui::komaphone_presets::DockSplits { color: 0.24, layers: 0.26 };
            for name in [
                "Hard Round",
                "Hard Round Fine",
                "Soft Round",
                "Watercolor Wet Edges",
                "Watercolor Wash",
                "Halftone Dots",
                "Halftone Screen",
                "Sponge Texture",
                "Canvas Texture",
            ] {
                if !app.ui.komaphone.dock.is_favorite(name) {
                    app.ui.komaphone.dock.toggle_favorite(name);
                }
            }
            app.ui.komaphone.dock.filter = photocraft_ui_egui::komaphone_presets::PresetFilter::Favorites;
        },
        settle_world,
    );
}
