//! Creative Tools UI, Shared Canvas 8-Layer Panel, Live Color Smudge / Blender,
//! Paint Bucket, Eyedropper, Workroom/Advanced `retouch.colorSmudge`, and
//! headless `wgpu` 1× (`1280×720`) + 2× (`2560×1440`) visual verification tests.

use std::sync::Arc;

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Vec2};
use photocraft_engine::{
    Session,
    paint::{BrushSettings, presets},
    scene::{
        CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
        shared::{AcceptedOp, DeviceId, Edit, LAYER_COUNT, OpId, WorldOp, WorldState},
        world_protocol::{CanvasSummary, Member, Person},
    },
    world_brush::to_stroke_brush,
    worlds::{Account, Canvas, Viewer},
};
use serde_json::json;

use crate::{
    PhotocraftApp, Services, Tool, komaphone_workspace,
    komaphone_world::{WorldLineCap, WorldLineOptions, WorldLineStyle, WorldShapeJoin, WorldShapeMode, WorldShapeOptions, WorldTool, select_world_tool_kind},
};

fn hex(n: u128) -> String {
    format!("{n:032x}")
}

fn canvas_id(n: u128) -> CanvasId {
    CanvasId::new(&hex(0xA000 + n)).unwrap()
}

fn owner_id(n: u128) -> OwnerId {
    OwnerId::new(&hex(0xB000 + n)).unwrap()
}

fn device_id(n: u128) -> DeviceId {
    DeviceId::new(&hex(0xC000 + n)).unwrap()
}

#[allow(clippy::too_many_arguments)]
fn make_layer_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4], erase: bool) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush;
    brush.size = size;
    brush.hardness = 0.92;
    brush.opacity = color[3];
    brush.color = color;
    brush.erase = erase;
    brush.seed = 700 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).unwrap();
    Stroke {
        id: StrokeId::new(&hex(0xD000 + id)).unwrap(),
        canvas,
        owner,
        revision: 0,
        anchor: RegionKey::default(),
        points: pts,
        width: f64::from(size),
        color: Srgba { rgba: color },
        erase,
        brush: Some(Box::new(sb)),
        samples: None,
        layer,
        preserve_alpha: false,
    }
}

fn apply_op(world: &mut WorldState, op_id: u128, author: OwnerId, device: DeviceId, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(device).unwrap();
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp { id: OpId::new(&hex(0xE000 + op_id)).unwrap(), canvas: world.canvas, author, device, sequence: seq, authority_epoch: 1, action },
        })
        .unwrap();
}

#[cfg(not(target_arch = "wasm32"))]
fn world_app_with_sqlite(world: WorldState, me: OwnerId, my_dev: DeviceId) -> (PhotocraftApp, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let worlds_path = tmp.path().join("worlds.sqlite");
    let mut session = Session::new();
    session.enable_worlds(worlds_path, Default::default()).unwrap();
    let cid = world.canvas;
    session.world_open(cid).unwrap();
    let home = coordinates::home(cid);
    let summary = CanvasSummary {
        canvas: cid,
        owner: me,
        name: world.name.clone(),
        initial_name: world.name.clone(),
        revision: world.revision,
        epoch: 1,
        updated_ms: 1_795_200_000_000,
        import_origin: None,
    };
    let world_arc = Arc::new(world);
    session.worlds.account = Some(Account { endpoint: "https://creative.example.invalid".into(), profile: me, device: my_dev });
    session.worlds.items = vec![summary.clone()];
    session.worlds.people = vec![Person { profile: me, display_name: "You".into() }];
    session.worlds.members = vec![Member { profile: me, owner: true }];
    session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer { camera: home, bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        notice: None,
    });
    let mut app = PhotocraftApp::new(session, Services::default());
    app.ui.komaphone.enabled = true;
    app.ui.world.open = true;
    (app, tmp)
}

fn run_world_frame(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, time: f64, events: Vec<Event>) -> egui::FullOutput {
    let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(time), events, ..Default::default() };
    let mut out = ctx.run_ui(raw, |ui| {
        crate::komaphone_world::shortcuts(app, ui.ctx());
        crate::komaphone_world::show(app, ui);
        crate::paint_mouse::show_picker(app, ui.ctx());
        crate::brush_panel::window(app, ui.ctx());
    });
    out.textures_delta.clear();
    out
}

fn click_control(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, time: f64, control_id: &str) {
    let rect = komaphone_workspace::control_rect(ctx, control_id).unwrap_or_else(|| panic!("missing control rect `{control_id}`"));
    let center = rect.center();
    run_world_frame(
        app,
        ctx,
        size,
        time,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: center, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    run_world_frame(app, ctx, size, time + 0.02, vec![]);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn layers_panel_eye_local_only_lock_hidden_refusal_rename_opacity_and_reorder() {
    let me = owner_id(1);
    let dev = device_id(1);
    let cid = canvas_id(1);
    let world = WorldState::new(cid, me, "Layer Controls Test".into()).unwrap();
    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    app.ui.komaphone.studio_mode = true;
    app.ui.komaphone.dock.splits = crate::komaphone_presets::DockSplits { color: 0.22, layers: 0.56 };
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);

    run_world_frame(&mut app, &ctx, size, 0.1, vec![]);
    run_world_frame(&mut app, &ctx, size, 0.2, vec![]);

    // 1. All 8 fixed layers appear top-to-bottom (`Layer 8` at top -> `Layer 1` at bottom).
    let mut prev_y = -1.0f32;
    for rev_idx in (0..LAYER_COUNT).rev() {
        let r = komaphone_workspace::control_rect(&ctx, &format!("world.layer.{rev_idx}.select"))
            .unwrap_or_else(|| panic!("layer {rev_idx} select row must be visible"));
        assert!(r.center().y > prev_y, "layer {rev_idx} should be positioned below previous top layer");
        prev_y = r.center().y;
    }

    // 2. Personal Eye toggle hides layer 0 locally ONLY (zero canonical/display revision change)
    //    and shows clickable "1 hidden" badge in header.
    let rev_before_eye = app.session.worlds.active.as_ref().unwrap().display.revision;
    click_control(&mut app, &ctx, size, 0.3, "world.layer.0.eye");
    assert_eq!(app.session.worlds.active.as_ref().unwrap().viewer.hidden_layers, 1u8);
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.revision, rev_before_eye);
    assert!(komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").is_some(), "header must show hidden-layers badge");

    // 3. Attempting Brush and Fill (and legacy Blender -> Brush) on locally hidden layer 0 refuses cleanly.
    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let p = draw_rect.center();
    for tool in [WorldTool::Brush, WorldTool::Blender, WorldTool::Fill] {
        select_world_tool_kind(&mut app, tool);
        run_world_frame(
            &mut app,
            &ctx,
            size,
            0.4,
            vec![
                Event::PointerMoved(p),
                Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
                Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
            ],
        );
        assert_eq!(app.ui.world.message.as_deref(), Some("This layer is hidden in your view"), "tool {tool:?} must refuse hidden layer");
        assert!(!app.ui.world.unfinished());
        assert_eq!(app.session.worlds.active.as_ref().unwrap().display.revision, rev_before_eye);
    }

    // Clicking header hidden-layers badge restores all locally hidden layers.
    click_control(&mut app, &ctx, size, 0.5, "world.hiddenLayersBadge");
    assert_eq!(app.session.worlds.active.as_ref().unwrap().viewer.hidden_layers, 0u8);
    assert!(komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").is_none());

    // 4. Shared Lock toggle locks layer 0 for everyone; Brush, Blender, Fill refuse with "Layer is locked".
    click_control(&mut app, &ctx, size, 0.6, "world.layer.0.lock");
    assert!(app.session.worlds.active.as_ref().unwrap().display.layers[0].locked);
    let rev_after_lock = app.session.worlds.active.as_ref().unwrap().display.revision;
    for tool in [WorldTool::Brush, WorldTool::Blender, WorldTool::Fill] {
        select_world_tool_kind(&mut app, tool);
        run_world_frame(
            &mut app,
            &ctx,
            size,
            0.7,
            vec![
                Event::PointerMoved(p),
                Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
                Event::PointerButton { pos: p, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
            ],
        );
        assert_eq!(app.ui.world.message.as_deref(), Some("Layer is locked"), "tool {tool:?} must refuse locked layer");
        assert_eq!(app.session.worlds.active.as_ref().unwrap().display.revision, rev_after_lock);
    }

    // 5. Select Layer 2, rename it via inline rename control, update opacity, and reorder up.
    click_control(&mut app, &ctx, size, 0.8, "world.layer.2.select");
    assert_eq!(app.session.worlds.active.as_ref().unwrap().viewer.active_layer, 2);

    click_control(&mut app, &ctx, size, 0.9, "world.layer.rename");
    assert!(app.ui.world.renaming_layer.is_some());
    if let Some((_, buf)) = app.ui.world.renaming_layer.as_mut() {
        *buf = "Lineart Ink".to_owned();
    }
    run_world_frame(
        &mut app,
        &ctx,
        size,
        1.0,
        vec![Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }],
    );
    run_world_frame(&mut app, &ctx, size, 1.05, vec![]);
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.layers[2].name, "Lineart Ink");

    // Opacity update through engine command seam.
    app.run("komaphone.world.updateLayer", json!({"layer": 2, "opacity": 0.65})).unwrap();
    assert!((app.session.worlds.active.as_ref().unwrap().display.layers[2].opacity - 0.65).abs() < 1e-4);

    // Reorder Layer 2 up one slot via Up button (commits after post-release debounce).
    let order_before = app.session.worlds.active.as_ref().unwrap().display.layer_order;
    click_control(&mut app, &ctx, size, 1.2, "world.layer.2.up");
    run_world_frame(&mut app, &ctx, size, 1.6, vec![]);
    let order_after = app.session.worlds.active.as_ref().unwrap().display.layer_order;
    assert_ne!(order_before, order_after);
    assert_eq!(order_after[3], 2);
    assert_eq!(order_after[2], 3);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn blender_presets_controls_shortcuts_and_presets_popup_group() {
    let me = owner_id(2);
    let dev = device_id(2);
    let cid = canvas_id(2);
    let world = WorldState::new(cid, me, "Blender Controls Test".into()).unwrap();
    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    app.ui.komaphone.studio_mode = true;
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);

    // Ensure "Blenders" group remains in `photocraft-paint` presets for the Advanced workspace,
    // while Shared Canvas removes `M`, the Blender tool button, inline pills, and Tune popover.
    let blender_group: Vec<_> = app.session.tools.presets.iter().filter(|p| p.group == "Blenders").map(|p| p.name.as_str()).collect();
    assert_eq!(blender_group, vec!["Blender Blur", "Blender Basic", "Blender Knife Edge", "Blender Textured Soft", "Blender Rake"]);

    run_world_frame(&mut app, &ctx, size, 0.1, vec![]);

    // M is no longer bound to Blender; G -> Fill, I -> Eyedropper, E -> Eraser, B -> Brush, F5 -> Brush Settings.
    let key_press = |k: Key| Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    run_world_frame(&mut app, &ctx, size, 0.2, vec![key_press(Key::M)]);
    run_world_frame(&mut app, &ctx, size, 0.22, vec![]);
    assert_eq!(app.ui.world.tool, WorldTool::Brush);
    assert!(app.session.tools.brush.smudge.is_none());

    for id in [
        "world.tool.blender",
        "world.blender.preset.blur",
        "world.blender.preset.basic",
        "world.blender.preset.knifeEdge",
        "world.blender.preset.texturedSoft",
        "world.blender.preset.rake",
        "world.blender.tune",
        "world.blender.strength",
        "world.blender.radius",
        "world.blender.colorRate",
        "world.blender.allLayers",
    ] {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_none(), "removed blender control {id} must not appear");
    }

    // G -> Fill (and exposes Tolerance, Expand, Anti-alias, All layers), I -> Pick color, F5 -> Brush Settings, X -> swap colors.
    run_world_frame(&mut app, &ctx, size, 0.7, vec![key_press(Key::G)]);
    assert_eq!(app.ui.world.tool, WorldTool::Fill);
    run_world_frame(&mut app, &ctx, size, 0.75, vec![]);
    for id in ["world.fill.tolerance", "world.fill.expand", "world.fill.antiAlias", "world.fill.allLayers"] {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_some(), "missing fill control {id}");
    }
    run_world_frame(&mut app, &ctx, size, 0.8, vec![key_press(Key::I)]);
    assert_eq!(app.ui.world.tool, WorldTool::Eyedropper);
    run_world_frame(&mut app, &ctx, size, 0.85, vec![key_press(Key::E)]);
    assert_eq!(app.ui.world.tool, WorldTool::Eraser);
    run_world_frame(&mut app, &ctx, size, 0.9, vec![key_press(Key::B)]);
    assert_eq!(app.ui.world.tool, WorldTool::Brush);
    let fg_before = app.session.tools.foreground;
    let bg_before = app.session.tools.background;
    run_world_frame(&mut app, &ctx, size, 0.95, vec![key_press(Key::X)]);
    assert_eq!(app.session.tools.foreground, bg_before);
    assert_eq!(app.session.tools.background, fg_before);
    assert!(!app.ui.panels.brush_settings);
    run_world_frame(&mut app, &ctx, size, 1.0, vec![key_press(Key::F5)]);
    assert!(app.ui.panels.brush_settings);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn paint_bucket_closed_fill_and_unclosed_area_notice() {
    let me = owner_id(3);
    let dev = device_id(3);
    let cid = canvas_id(3);
    let mut world = WorldState::new(cid, me, "Paint Bucket Test".into()).unwrap();
    // Draw a closed dark-ink square around the canvas origin `[-90..90] × [-90..90]`.
    let outline = make_layer_stroke(
        cid,
        1,
        me,
        0,
        vec![[-90.0, -90.0], [90.0, -90.0], [90.0, 90.0], [-90.0, 90.0], [-90.0, -90.0]],
        14.0,
        [0.08, 0.08, 0.12, 1.0],
        false,
    );
    apply_op(&mut world, 1, me, dev, Edit::AddStroke { stroke: outline });

    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    app.run("tools.setColors", json!({"foreground": [0.12, 0.72, 0.62, 1.0]})).unwrap();
    select_world_tool_kind(&mut app, WorldTool::Fill);

    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    run_world_frame(&mut app, &ctx, size, 0.1, vec![]);
    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();

    // 1. Click INSIDE the closed square -> fills cleanly and adds a PatchKind::Fill!
    let inside = draw_rect.center();
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.2,
        vec![
            Event::PointerMoved(inside),
            Event::PointerButton { pos: inside, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: inside, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(app.ui.world.message.is_none(), "closed fill must succeed, got {:?}", app.ui.world.message);
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.patches.len(), 1);

    // 2. Click OUTSIDE the square (open area reaching viewport border) -> refuses cleanly with
    //    exact notice "Area isn't closed on screen" and emits ZERO new patch!
    let outside = draw_rect.min + Vec2::new(24.0, 24.0);
    let rev_before = app.session.worlds.active.as_ref().unwrap().display.revision;
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.3,
        vec![
            Event::PointerMoved(outside),
            Event::PointerButton { pos: outside, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: outside, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert_eq!(app.ui.world.message.as_deref(), Some("Area isn't closed on screen"));
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.patches.len(), 1);
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.revision, rev_before);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn eyedropper_tool_and_alt_click_preserve_alt_mousewheel_pan() {
    let me = owner_id(4);
    let dev = device_id(4);
    let cid = canvas_id(4);
    let mut world = WorldState::new(cid, me, "Eyedropper Test".into()).unwrap();
    // Solid vivid orange stroke on Layer 0 at center, covered by vivid green stroke on Layer 1.
    let orange = [0.94, 0.42, 0.10, 1.0];
    let green = [0.10, 0.78, 0.24, 1.0];
    apply_op(&mut world, 1, me, dev, Edit::AddStroke { stroke: make_layer_stroke(cid, 1, me, 0, vec![[-80.0, 0.0], [80.0, 0.0]], 80.0, orange, false) });
    apply_op(&mut world, 2, me, dev, Edit::AddStroke { stroke: make_layer_stroke(cid, 2, me, 1, vec![[-80.0, 0.0], [80.0, 0.0]], 80.0, green, false) });

    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    app.run("tools.setColors", json!({"foreground": [0.0, 0.0, 0.0, 1.0]})).unwrap();

    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    run_world_frame(&mut app, &ctx, size, 0.1, vec![]);
    let draw_rect = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let center = draw_rect.center();
    let rev_before = app.session.worlds.active.as_ref().unwrap().display.revision;

    // 1. Pick color (I) samples topmost visible green stroke, emitting ZERO server ops.
    select_world_tool_kind(&mut app, WorldTool::Eyedropper);
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.2,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: center, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    let fg1 = app.session.tools.foreground;
    assert!((fg1[0] - green[0]).abs() < 0.04 && (fg1[1] - green[1]).abs() < 0.04 && (fg1[2] - green[2]).abs() < 0.04, "expected green, got {fg1:?}");
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.revision, rev_before);

    // 2. Locally hide Layer 1, switch to Brush, and Alt+click -> samples Layer 0 orange without starting a draft!
    app.run("komaphone.world.setLayerHidden", json!({"layer": 1, "hidden": true})).unwrap();
    select_world_tool_kind(&mut app, WorldTool::Brush);
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.3,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::ALT },
            Event::PointerButton { pos: center, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::ALT },
        ],
    );
    let fg2 = app.session.tools.foreground;
    assert!((fg2[0] - orange[0]).abs() < 0.04 && (fg2[1] - orange[1]).abs() < 0.04 && (fg2[2] - orange[2]).abs() < 0.04, "expected orange, got {fg2:?}");
    assert!(!app.ui.world.unfinished(), "Alt+click quick-pick must not start a brush stroke");
    assert_eq!(app.session.worlds.active.as_ref().unwrap().display.revision, rev_before);

    // 3. Alt + MouseWheel still pans the camera cleanly without triggering a color pick!
    let cam_before = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.4,
        vec![
            Event::PointerMoved(center),
            Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(60.0, -40.0),
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::ALT,
            },
        ],
    );
    let cam_after = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    assert_ne!(cam_before, cam_after, "Alt+MouseWheel must pan camera");
    assert_eq!(app.session.tools.foreground, fg2, "Alt+MouseWheel must not overwrite foreground color");
}

#[test]
fn workroom_and_advanced_color_smudge_preset_wiring_and_f5_panel() {
    let mut session = Session::new();
    session.execute("file.new", json!({"width": 128, "height": 64, "background": "transparent"})).unwrap();
    // Paint red on left half [0..64) and blue on right half [64..128).
    session
        .edit("paint two-tone", |doc, _| {
            let id = doc.layers[0].id;
            let surf = doc.layer_mut(id).unwrap().surface_mut().unwrap();
            let fmt = surf.format();
            let n = fmt.channels();
            let mut data = vec![0.0f32; 128 * 64 * n];
            let mut enc = [0.0f32; 8];
            for y in 0..64i32 {
                for x in 0..128i32 {
                    let rgba = if x < 64 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] };
                    photocraft_raster::from_rgba_into(&fmt, rgba, &mut enc);
                    let i = (y * 128 + x) as usize * n;
                    data[i..i + n].copy_from_slice(&enc[..n]);
                }
            }
            surf.write_region(photocraft_geom::Rect::new(0, 0, 128, 64), &data);
            Ok(photocraft_geom::Rect::new(0, 0, 128, 64))
        })
        .unwrap();

    let mut app = PhotocraftApp::new(session, Services::default());
    app.ui.komaphone.enabled = true;
    app.ui.tool = Tool::Brush;
    app.ui.panels.brush_settings = true;

    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    let journal_before = app.session.journal.len();
    let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(0.1), ..Default::default() };
    ctx.run_ui(raw, |ui| {
        crate::brush_panel::window(&mut app, ui.ctx());
    })
    .textures_delta
    .clear();
    assert_eq!(app.session.journal.len(), journal_before, "idle F5 Brush Settings render must issue zero commands");
    assert!(
        komaphone_workspace::control_rect(&ctx, "brushSettings.colorSmudge.enable").is_none(),
        "Komaphone must hide Color Smudge section in Brush Settings"
    );
    let render_brushes_texts = |app: &mut PhotocraftApp| -> Vec<String> {
        let bctx = egui::Context::default();
        PhotocraftApp::setup_context(&bctx, app.ui.theme);
        let mut out =
            bctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 4200.0))), ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| crate::brushes_tab::show(app, ui));
            });
        out.textures_delta.clear();
        let mut texts = Vec::new();
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        for cs in &out.shapes {
            collect(&cs.shape, &mut texts);
        }
        texts
    };
    let koma_texts = render_brushes_texts(&mut app);
    assert!(!koma_texts.iter().any(|t| t == "Blenders"), "Komaphone Brushes tab must hide Blenders group: {koma_texts:?}");

    // 1. In Advanced workspace, Blenders group remains visible, selecting "Blender Basic" enables smudge, and Brush Settings disables it cleanly.
    app.ui.komaphone.enabled = false;
    let adv_texts = render_brushes_texts(&mut app);
    assert!(adv_texts.iter().any(|t| t == "Blenders"), "Advanced Brushes tab must retain Blenders group");
    app.run("tools.setBrush", json!({"preset": "Blender Basic"})).unwrap();
    assert!(app.session.tools.brush.smudge.is_some());
    let before_off = app.session.tools.brush.clone();
    let mut after_off = before_off.clone();
    after_off.smudge = None;
    crate::brush_panel::commit(&mut app, &before_off, &after_off);
    assert!(app.session.tools.brush.smudge.is_none(), "disabling smudge in Brush Settings must clear BrushSettings.smudge via tools.setBrush");

    // 2. Re-select "Blender Basic" and finish a Brush stroke across the red/blue seam -> must dispatch `retouch.colorSmudge`!
    app.run("tools.setBrush", json!({"preset": "Blender Basic"})).unwrap();
    let drag = crate::canvas::Drag::new(
        Tool::Brush,
        [42.0, 32.0],
        vec![[42.0, 32.0, 1.0], [56.0, 32.0, 1.0], [72.0, 32.0, 1.0], [86.0, 32.0, 1.0]],
        Modifiers::NONE,
        false,
    );
    crate::canvas::finish_gesture(&mut app, drag);
    assert_eq!(app.session.journal.last().map(|e| e.0.as_str()), Some("retouch.colorSmudge"));
    let px = {
        let st = app.session.active().unwrap();
        let id = st.active_layer.unwrap();
        st.doc.layer(id).unwrap().surface().unwrap().rgba(70, 32)
    };
    assert!(px[0] > 0.15 && px[2] > 0.02 && px[2] < 0.95, "Blender Basic must pull red pigment into blue half: {px:?}");

    // Undo restores exact pure blue pixel.
    app.run("edit.undo", json!({})).unwrap();
    let restored = {
        let st = app.session.active().unwrap();
        let id = st.active_layer.unwrap();
        st.doc.layer(id).unwrap().surface().unwrap().rgba(70, 32)
    };
    assert!(restored[0] < 0.02 && restored[2] > 0.98, "Undo must restore original blue pixel: {restored:?}");

    // 3. Default Tool::Smudge (without BrushSettings.smudge) still routes to Photoshop `paint.smudge`.
    crate::tool_memory::select(&mut app, Tool::Smudge);
    crate::paint_mouse::sync_tool_brush(&mut app);
    assert!(app.session.tools.brush.smudge.is_none());
    let ps_drag = crate::canvas::Drag::new(Tool::Smudge, [50.0, 32.0], vec![[50.0, 32.0, 1.0], [78.0, 32.0, 1.0]], Modifiers::NONE, false);
    crate::canvas::finish_gesture(&mut app, ps_drag);
    assert_eq!(app.session.journal.last().map(|e| e.0.as_str()), Some("paint.smudge"));
}

#[test]
fn line_tool_ui_shortcuts_resize_and_control_cleanup() {
    let me = owner_id(41);
    let dev = device_id(41);
    let cid = canvas_id(41);
    let world = WorldState::new(cid, me, "Line Controls Test".into()).unwrap();
    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    let viewport = Rect::from_min_size(Pos2::ZERO, size);
    let key_event = |k: Key, modifiers: Modifiers| Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers };

    // 1. Komaphone is Studio-only: Line button exposes `U`, Style & Arrows pills inline, and registers all IDs in control::inspect.
    app.ui.komaphone.studio_mode = false;
    run_world_frame(&mut app, &ctx, size, 0.05, vec![]);
    assert!(app.ui.komaphone.studio_mode, "Komaphone resolves to Studio-only");
    assert!(komaphone_workspace::control_rect(&ctx, "world.tool.line").is_some(), "Line tool must be visible");
    run_world_frame(&mut app, &ctx, size, 0.10, vec![key_event(Key::U, Modifiers::NONE)]);
    run_world_frame(&mut app, &ctx, size, 0.12, vec![]);
    assert_eq!(app.ui.world.tool, WorldTool::Line);
    assert_eq!(app.ui.tool, Tool::Line);
    for id in ["world.tool.line", "world.width", "world.opacity", "world.line.style", "world.line.arrows", "world.brush.lockWidth"] {
        let r = komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing line control `{id}`"));
        assert!(viewport.contains_rect(r), "`{id}` clipped at 1280x720: {r:?}");
    }

    click_control(&mut app, &ctx, size, 0.18, "world.line.style");
    for id in
        ["world.line.style.solid", "world.line.style.dashed", "world.line.style.dotted", "world.line.cap.round", "world.line.cap.flat", "world.line.cap.square"]
    {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_some(), "missing line style popover control `{id}`");
    }
    click_control(&mut app, &ctx, size, 0.24, "world.line.style.dashed");
    assert_eq!(app.ui.world.line.style, WorldLineStyle::Dashed);
    run_world_frame(&mut app, &ctx, size, 0.28, vec![key_event(Key::Escape, Modifiers::NONE)]);
    run_world_frame(&mut app, &ctx, size, 0.30, vec![]);

    click_control(&mut app, &ctx, size, 0.42, "world.line.arrows");
    for id in ["world.line.arrowStart", "world.line.arrowEnd", "world.line.arrowWidth", "world.line.arrowLength", "world.line.arrowConcavity"] {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_some(), "missing studio arrows control `{id}`");
    }
    let inspected = crate::control::inspect(&app, &ctx);
    for id in ["world.tool.line", "world.line.style", "world.line.arrows", "world.line.arrowEnd"] {
        assert!(inspected["roomControls"].get(id).is_some(), "control::inspect missing `{id}`");
    }
    run_world_frame(&mut app, &ctx, size, 0.48, vec![key_event(Key::Escape, Modifiers::NONE)]);
    run_world_frame(&mut app, &ctx, size, 0.50, vec![]);

    // 3. Bracket keys and Alt+Right-drag resize Line without mutating Brush size/hardness or opening Quick Wheel.
    app.session.tools.brush.size = 42.0;
    app.session.tools.brush.hardness = 0.25;
    app.ui.world.line.weight = 10.0;
    app.ui.world.line.opacity = 0.8;
    run_world_frame(&mut app, &ctx, size, 0.55, vec![key_event(Key::CloseBracket, Modifiers::NONE)]);
    assert_eq!(app.ui.world.line.weight, 13.0);
    assert_eq!(app.session.tools.brush.size, 42.0);
    run_world_frame(&mut app, &ctx, size, 0.58, vec![key_event(Key::OpenBracket, Modifiers::NONE)]);
    assert_eq!(app.ui.world.line.weight, 10.0);
    run_world_frame(&mut app, &ctx, size, 0.60, vec![key_event(Key::CloseBracket, Modifiers::SHIFT)]);
    assert_eq!(app.session.tools.brush.hardness, 0.25);

    let center = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap().center();
    // Plain right-click does not open Quick Wheel on Line.
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.64,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Secondary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: center, button: PointerButton::Secondary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(!app.ui.komaphone.quick_wheel.open);

    // Alt+Right-drag adjusts line.weight and line.opacity.
    app.ui.world.line.weight = 20.0;
    app.ui.world.line.opacity = 0.5;
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.68,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Secondary, pressed: true, modifiers: Modifiers::ALT },
            Event::PointerMoved(center + Vec2::new(15.0, 40.0)),
            Event::PointerButton { pos: center + Vec2::new(15.0, 40.0), button: PointerButton::Secondary, pressed: false, modifiers: Modifiers::ALT },
        ],
    );
    assert!((app.ui.world.line.weight - 50.0).abs() < 1e-3, "got {}", app.ui.world.line.weight);
    assert!((app.ui.world.line.opacity - 0.7).abs() < 1e-3, "got {}", app.ui.world.line.opacity);
    assert_eq!(app.session.tools.brush.size, 42.0);
    assert!(!app.ui.world.unfinished());

    // 4. Switching back to Brush forgets all `world.line.*` rects.
    run_world_frame(&mut app, &ctx, size, 0.75, vec![key_event(Key::B, Modifiers::NONE)]);
    run_world_frame(&mut app, &ctx, size, 0.77, vec![]);
    assert_eq!(app.ui.world.tool, WorldTool::Brush);
    for id in ["world.line.style", "world.line.arrows", "world.line.arrowStart", "world.line.style.solid"] {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_none(), "stale `{id}` after switching to Brush");
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn line_tool_commits_stroke_and_patch_with_modifiers_cancel_locks_and_undo() {
    use photocraft_engine::scene::shared::PatchKind;

    let me = owner_id(42);
    let dev = device_id(42);
    let cid = canvas_id(42);
    let world = WorldState::new(cid, me, "Line Commit Test".into()).unwrap();
    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    let step_until_idle = |app: &mut PhotocraftApp, t: &mut f64| {
        for _ in 0..4 {
            run_world_frame(app, &ctx, size, *t, vec![]);
            *t += 0.02;
            if !app.ui.world.unfinished() {
                break;
            }
        }
    };
    let mut t = 0.05;
    select_world_tool_kind(&mut app, WorldTool::Line);
    app.run("tools.setColors", json!({ "foreground": [0.85, 0.2, 0.15, 1.0] })).unwrap();
    run_world_frame(&mut app, &ctx, size, t, vec![]);
    t += 0.05;
    let draw = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let c = draw.center();

    // 1. Short click (< 1 px) is ignored cleanly.
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: c + Vec2::new(0.4, 0.2), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    assert!(!app.ui.world.unfinished());
    assert!(app.session.worlds.active.as_ref().unwrap().display.strokes.is_empty());
    assert!(app.ui.world.message.is_none());

    // 2. Escape mid-drag cancels without committing.
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerMoved(c + Vec2::new(120.0, 30.0)),
        ],
    );
    t += 0.05;
    assert!(app.ui.world.unfinished());
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: c + Vec2::new(120.0, 30.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    assert!(!app.ui.world.unfinished());
    assert!(app.session.worlds.active.as_ref().unwrap().display.strokes.is_empty());

    // 3. Solid round line with Shift 45° snap and 60% opacity -> 2-point Stroke (`brush: None`).
    app.ui.world.line = WorldLineOptions { weight: 8.0, opacity: 0.6, style: WorldLineStyle::Solid, cap: WorldLineCap::Round, ..Default::default() };
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::SHIFT },
            Event::PointerMoved(c + Vec2::new(100.0, 8.0)),
            Event::PointerButton { pos: c + Vec2::new(100.0, 8.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::SHIFT },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert_eq!(active.display.strokes.len(), 1, "msg={:?} err={:?} unfinished={}", app.ui.world.message, app.session.worlds.error, app.ui.world.unfinished());
    assert_eq!(active.display.patches.len(), 0);
    let s1 = active.display.strokes.values().next().unwrap();
    let s1_id = s1.stroke.id;
    let s1_brush = s1.stroke.brush.as_deref().expect("semi-transparent line must encode StrokeBrush");
    assert!((s1_brush.opacity - 0.6).abs() < 1e-4);
    assert_eq!(s1.stroke.points.len(), 2);
    assert!((s1.stroke.width - 8.0).abs() < 1e-4);
    assert!((s1.stroke.color.rgba[3] - 0.6).abs() < 1e-4);
    assert!((s1.stroke.points[0][1] - s1.stroke.points[1][1]).abs() < 1e-4, "Shift must snap horizontal: {:?}", s1.stroke.points);
    assert!(!app.ui.komaphone.quick_wheel.recent_colors.is_empty(), "committed line should record recent color");

    // 4. Opaque line with Space held mid-drag repositions both endpoints without panning and uses legacy `brush: None`.
    app.ui.world.line.opacity = 1.0;
    let cam_before = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    let start2 = c + Vec2::new(-80.0, -40.0);
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(start2),
            Event::PointerButton { pos: start2, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerMoved(start2 + Vec2::new(60.0, 0.0)),
            Event::Key { key: Key::Space, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE },
            Event::PointerMoved(start2 + Vec2::new(80.0, 30.0)),
            Event::Key { key: Key::Space, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: start2 + Vec2::new(80.0, 30.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert_eq!(active.viewer.camera, cam_before, "Space mid-drag must reposition line, not pan");
    let s2 = active.display.strokes.values().find(|s| s.stroke.id != s1_id).unwrap();
    assert!(s2.stroke.brush.is_none(), "opaque solid round line should stay on legacy brush: None capsule");
    let seg_dx = s2.stroke.points[1][0] - s2.stroke.points[0][0];
    let seg_dy = s2.stroke.points[1][1] - s2.stroke.points[0][1];
    assert!((seg_dx - 60.0).abs() < 0.5 && seg_dy.abs() < 0.5, "repositioned line kept span (60,0): ({seg_dx}, {seg_dy})");
    let expected_start2 = start2 + Vec2::new(20.0, 30.0);
    let view =
        photocraft_engine::scene::Viewport { camera: active.viewer.camera.clone(), width: draw.width().floor() as u32, height: draw.height().floor() as u32 };
    let actual_start2_screen = coordinates::point(&s2.stroke.anchor, s2.stroke.points[0]).and_then(|p| coordinates::point_to_screen(&view, p)).unwrap();
    let expected_local = [f64::from(expected_start2.x - draw.left()), f64::from(expected_start2.y - draw.top())];
    assert!(
        (actual_start2_screen[0] - expected_local[0]).abs() < 1.0 && (actual_start2_screen[1] - expected_local[1]).abs() < 1.0,
        "start shifted by (+20,+30): actual={actual_start2_screen:?} expected={expected_local:?}"
    );

    // 5. Dashed line with end arrowhead & flat cap -> atomic PatchKind::Fill with exact opacity, undoable in 1 step.
    app.ui.world.line = WorldLineOptions {
        weight: 6.0,
        opacity: 0.75,
        style: WorldLineStyle::Dashed,
        cap: WorldLineCap::Flat,
        arrow_start: false,
        arrow_end: true,
        arrow_width: 24.0,
        arrow_length: 28.0,
        arrow_concavity: 25.0,
    };
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c + Vec2::new(-120.0, 60.0)),
            Event::PointerButton { pos: c + Vec2::new(-120.0, 60.0), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerMoved(c + Vec2::new(120.0, 60.0)),
            Event::PointerButton { pos: c + Vec2::new(120.0, 60.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert_eq!(active.display.patches.len(), 1, "dashed arrow line must commit as PatchKind::Fill; msg={:?}", app.ui.world.message);
    let p = active.display.patches.values().next().unwrap();
    assert!(p.visible);
    match &p.patch.kind {
        PatchKind::Fill { color, mask_byte_len, .. } => {
            assert!((color.rgba[3] - 0.75).abs() < 1e-4);
            assert!(*mask_byte_len > 0);
        }
        other => panic!("expected PatchKind::Fill, got {other:?}"),
    }

    // Undo hides the patch in one step, leaving the two strokes intact.
    assert!(app.run("komaphone.world.undo", json!({})).is_ok());
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert!(!active.display.patches.values().next().unwrap().visible);
    assert_eq!(active.display.strokes.values().filter(|s| s.visible).count(), 2);

    // 6. Canvas width lock keeps local width fixed across 2x zoom change.
    app.ui.world.line = WorldLineOptions { weight: 10.0, opacity: 1.0, style: WorldLineStyle::Solid, cap: WorldLineCap::Round, ..Default::default() };
    app.ui.world.tools.lock_width = true;
    app.ui.world.line_locked_width = None;
    run_world_frame(&mut app, &ctx, size, t, vec![]);
    t += 0.05;
    app.session.worlds.active.as_mut().unwrap().viewer.camera.zoom = 2.0;
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerMoved(c + Vec2::new(80.0, 0.0)),
            Event::PointerButton { pos: c + Vec2::new(80.0, 0.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let s_locked = app.session.worlds.active.as_ref().unwrap().display.strokes.values().max_by_key(|s| s.created_revision).unwrap();
    assert!((s_locked.stroke.width - 10.0).abs() < 1e-3, "locked width should stay 10.0 local at 2x zoom, got {}", s_locked.stroke.width);

    // 7. Locked and hidden layers refuse starting a line draft.
    assert!(app.run("komaphone.world.setLayerHidden", json!({ "layer": 0, "hidden": true })).is_ok());
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![Event::PointerMoved(c), Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    t += 0.05;
    assert!(app.ui.world.line_draft.is_none());
    assert_eq!(app.ui.world.message.as_deref(), Some("This layer is hidden in your view"));

    assert!(app.run("komaphone.world.setLayerHidden", json!({ "layer": 0, "hidden": false })).is_ok());
    assert!(app.run("komaphone.world.updateLayer", json!({ "layer": 0, "locked": true })).is_ok());
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![Event::PointerMoved(c), Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    assert!(app.ui.world.line_draft.is_none());
    assert_eq!(app.ui.world.message.as_deref(), Some("Layer is locked"));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn shape_tools_controls_shortcuts_popovers_and_resize() {
    let me = owner_id(43);
    let dev = device_id(43);
    let cid = canvas_id(43);
    let world = WorldState::new(cid, me, "Shape Controls Test".into()).unwrap();
    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    let viewport = Rect::from_min_size(Pos2::ZERO, size);
    let key_event = |k: Key, modifiers: Modifiers| Event::Key { key: k, physical_key: None, pressed: true, repeat: false, modifiers };

    // 1. All 3 new shape buttons sit in the left rail without clipping.
    run_world_frame(&mut app, &ctx, size, 0.05, vec![]);
    for id in ["world.tool.line", "world.tool.rectangle", "world.tool.triangle", "world.tool.ellipse"] {
        let r = komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing `{id}`"));
        assert!(viewport.contains_rect(r), "`{id}` clipped at 1280x720: {r:?}");
    }

    // 2. Shift+U cycles Line -> Rectangle -> Triangle -> Ellipse -> Line, and U remembers last shape.
    run_world_frame(&mut app, &ctx, size, 0.08, vec![key_event(Key::U, Modifiers::NONE)]);
    assert_eq!(app.ui.world.tool, WorldTool::Line);
    run_world_frame(&mut app, &ctx, size, 0.10, vec![key_event(Key::U, Modifiers::SHIFT)]);
    assert_eq!(app.ui.world.tool, WorldTool::Rectangle);
    assert_eq!(app.ui.tool, Tool::Rectangle);
    run_world_frame(&mut app, &ctx, size, 0.12, vec![key_event(Key::U, Modifiers::SHIFT)]);
    assert_eq!(app.ui.world.tool, WorldTool::Triangle);
    assert_eq!(app.ui.tool, Tool::Triangle);
    run_world_frame(&mut app, &ctx, size, 0.14, vec![key_event(Key::U, Modifiers::SHIFT)]);
    assert_eq!(app.ui.world.tool, WorldTool::Ellipse);
    assert_eq!(app.ui.tool, Tool::EllipseShape);
    run_world_frame(&mut app, &ctx, size, 0.16, vec![key_event(Key::B, Modifiers::NONE)]);
    assert_eq!(app.ui.world.tool, WorldTool::Brush);
    run_world_frame(&mut app, &ctx, size, 0.18, vec![key_event(Key::U, Modifiers::NONE)]);
    assert_eq!(app.ui.world.tool, WorldTool::Ellipse, "U should return to last-used shape tool");
    run_world_frame(&mut app, &ctx, size, 0.20, vec![key_event(Key::U, Modifiers::SHIFT)]);
    assert_eq!(app.ui.world.tool, WorldTool::Line);

    // 3. Rectangle & Triangle expose Outline/Fill, Size, Opac, Style, Radius, Lock; Ellipse omits Radius.
    click_control(&mut app, &ctx, size, 0.24, "world.tool.rectangle");
    assert_eq!(app.ui.world.tool, WorldTool::Rectangle);
    for id in [
        "world.shape.mode.outline",
        "world.shape.mode.fill",
        "world.width",
        "world.opacity",
        "world.shape.style",
        "world.shape.radius",
        "world.brush.lockWidth",
    ] {
        let r = komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing rectangle control `{id}`"));
        assert!(viewport.contains_rect(r), "`{id}` clipped at 1280x720: {r:?}");
    }

    // Style popover lists patterns + corner joins and updates `app.ui.world.shape`.
    click_control(&mut app, &ctx, size, 0.30, "world.shape.style");
    for id in [
        "world.shape.style.solid",
        "world.shape.style.dashed",
        "world.shape.style.dotted",
        "world.shape.join.miter",
        "world.shape.join.round",
        "world.shape.join.bevel",
    ] {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_some(), "missing shape style control `{id}`");
    }
    let inspected = crate::control::inspect(&app, &ctx);
    for id in ["world.tool.rectangle", "world.tool.triangle", "world.tool.ellipse", "world.shape.mode.outline", "world.shape.style", "world.shape.join.round"] {
        assert!(inspected["roomControls"].get(id).is_some(), "control::inspect missing `{id}`");
    }
    click_control(&mut app, &ctx, size, 0.36, "world.shape.style.dashed");
    click_control(&mut app, &ctx, size, 0.40, "world.shape.join.round");
    assert_eq!(app.ui.world.shape.style, WorldLineStyle::Dashed);
    assert_eq!(app.ui.world.shape.join, WorldShapeJoin::Round);
    run_world_frame(&mut app, &ctx, size, 0.44, vec![key_event(Key::Escape, Modifiers::NONE)]);
    run_world_frame(&mut app, &ctx, size, 0.46, vec![]);

    // Clicking Fill switches mode cleanly; Ellipse hides `world.shape.radius`.
    click_control(&mut app, &ctx, size, 0.50, "world.shape.mode.fill");
    assert_eq!(app.ui.world.shape.mode, WorldShapeMode::Fill);
    click_control(&mut app, &ctx, size, 0.54, "world.tool.ellipse");
    assert_eq!(app.ui.world.tool, WorldTool::Ellipse);
    assert!(komaphone_workspace::control_rect(&ctx, "world.shape.radius").is_none(), "Ellipse must hide corner radius");
    click_control(&mut app, &ctx, size, 0.58, "world.tool.triangle");
    assert_eq!(app.ui.world.tool, WorldTool::Triangle);
    assert!(komaphone_workspace::control_rect(&ctx, "world.shape.radius").is_some(), "Triangle must show corner radius");

    // 4. Bracket keys and Alt+Right-drag resize shape without mutating Brush or Line or opening Quick Wheel.
    app.session.tools.brush.size = 42.0;
    app.session.tools.brush.hardness = 0.25;
    app.ui.world.line.weight = 14.0;
    app.ui.world.shape.stroke_width = 10.0;
    app.ui.world.shape.opacity = 0.8;
    run_world_frame(&mut app, &ctx, size, 0.62, vec![key_event(Key::CloseBracket, Modifiers::NONE)]);
    assert_eq!(app.ui.world.shape.stroke_width, 13.0);
    assert_eq!(app.session.tools.brush.size, 42.0);
    assert_eq!(app.ui.world.line.weight, 14.0);
    run_world_frame(&mut app, &ctx, size, 0.64, vec![key_event(Key::OpenBracket, Modifiers::NONE)]);
    assert_eq!(app.ui.world.shape.stroke_width, 10.0);
    run_world_frame(&mut app, &ctx, size, 0.66, vec![key_event(Key::CloseBracket, Modifiers::SHIFT)]);
    assert_eq!(app.session.tools.brush.hardness, 0.25);

    let center = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap().center();
    // Plain right-click does not open Quick Wheel on shapes.
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.70,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Secondary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: center, button: PointerButton::Secondary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    assert!(!app.ui.komaphone.quick_wheel.open);

    // Alt+Right-drag adjusts shape.stroke_width and shape.opacity.
    app.ui.world.shape.stroke_width = 20.0;
    app.ui.world.shape.opacity = 0.5;
    run_world_frame(
        &mut app,
        &ctx,
        size,
        0.74,
        vec![
            Event::PointerMoved(center),
            Event::PointerButton { pos: center, button: PointerButton::Secondary, pressed: true, modifiers: Modifiers::ALT },
            Event::PointerMoved(center + Vec2::new(15.0, 40.0)),
            Event::PointerButton { pos: center + Vec2::new(15.0, 40.0), button: PointerButton::Secondary, pressed: false, modifiers: Modifiers::ALT },
        ],
    );
    assert!((app.ui.world.shape.stroke_width - 50.0).abs() < 1e-3, "got {}", app.ui.world.shape.stroke_width);
    assert!((app.ui.world.shape.opacity - 0.7).abs() < 1e-3, "got {}", app.ui.world.shape.opacity);
    assert_eq!(app.session.tools.brush.size, 42.0);
    assert_eq!(app.ui.world.line.weight, 14.0);
    assert!(!app.ui.world.unfinished());

    // 5. Switching back to Brush forgets all `world.shape.*` rects, and JSON round-trip preserves new tools.
    run_world_frame(&mut app, &ctx, size, 0.78, vec![key_event(Key::B, Modifiers::NONE)]);
    run_world_frame(&mut app, &ctx, size, 0.80, vec![]);
    assert_eq!(app.ui.world.tool, WorldTool::Brush);
    for id in ["world.shape.mode.outline", "world.shape.mode.fill", "world.shape.style", "world.shape.radius", "world.shape.join.miter"] {
        assert!(komaphone_workspace::control_rect(&ctx, id).is_none(), "stale `{id}` after switching to Brush");
    }
    for tool in [WorldTool::Rectangle, WorldTool::Triangle, WorldTool::Ellipse] {
        let round: WorldTool = serde_json::from_str(&serde_json::to_string(&tool).unwrap()).unwrap();
        assert_eq!(round, tool);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn shape_tools_commit_outline_fill_modifiers_cancel_locks_and_undo() {
    use photocraft_engine::scene::shared::PatchKind;

    let me = owner_id(44);
    let dev = device_id(44);
    let cid = canvas_id(44);
    let world = WorldState::new(cid, me, "Shape Commit Test".into()).unwrap();
    let (mut app, _tmp) = world_app_with_sqlite(world, me, dev);
    let ctx = egui::Context::default();
    let size = Vec2::new(1280.0, 720.0);
    let step_until_idle = |app: &mut PhotocraftApp, t: &mut f64| {
        for _ in 0..4 {
            run_world_frame(app, &ctx, size, *t, vec![]);
            *t += 0.02;
            if !app.ui.world.unfinished() {
                break;
            }
        }
    };
    let mut t = 0.05;
    select_world_tool_kind(&mut app, WorldTool::Rectangle);
    app.run("tools.setColors", json!({ "foreground": [0.15, 0.55, 0.85, 1.0] })).unwrap();
    run_world_frame(&mut app, &ctx, size, t, vec![]);
    t += 0.05;
    let draw = komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
    let c = draw.center();

    // 1. Short click (< 1 px) is ignored cleanly.
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerButton { pos: c + Vec2::new(0.4, 0.2), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    assert!(!app.ui.world.unfinished());
    assert!(app.session.worlds.active.as_ref().unwrap().display.patches.is_empty());
    assert!(app.ui.world.message.is_none());

    // 2. Escape mid-drag (even with Alt held) cancels without committing.
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::ALT },
            Event::PointerMoved(c + Vec2::new(80.0, 60.0)),
        ],
    );
    t += 0.05;
    assert!(app.ui.world.shape_draft.is_some(), "Alt+drag on Rectangle must start centered shape drag, not eyedropper");
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::ALT },
            Event::PointerButton { pos: c + Vec2::new(80.0, 60.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::ALT },
        ],
    );
    t += 0.05;
    assert!(!app.ui.world.unfinished());
    assert!(app.session.worlds.active.as_ref().unwrap().display.patches.is_empty());

    // 3. Rectangle Outline with Shift (Square) + Alt (centered) + 70% opacity -> 1 atomic PatchKind::Fill.
    app.ui.world.shape = WorldShapeOptions {
        mode: WorldShapeMode::Outline,
        stroke_width: 6.0,
        opacity: 0.7,
        style: WorldLineStyle::Solid,
        join: WorldShapeJoin::Miter,
        corner_radius: 12.0,
    };
    let mods_sa = Modifiers::SHIFT | Modifiers::ALT;
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c),
            Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: mods_sa },
            Event::PointerMoved(c + Vec2::new(60.0, 25.0)),
            Event::PointerButton { pos: c + Vec2::new(60.0, 25.0), button: PointerButton::Primary, pressed: false, modifiers: mods_sa },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert_eq!(active.display.patches.len(), 1, "msg={:?}", app.ui.world.message);
    let p1 = active.display.patches.values().next().unwrap();
    let p1_id = p1.patch.id;
    assert!((p1.patch.width - p1.patch.height).abs() < 2.0, "Shift square must have equal width/height: {} vs {}", p1.patch.width, p1.patch.height);
    assert!(p1.patch.width > 110.0, "Alt centered drag doubles radius to ~120+: got {}", p1.patch.width);
    match &p1.patch.kind {
        PatchKind::Fill { color, mask_byte_len, .. } => {
            assert!((color.rgba[3] - 0.7).abs() < 1e-4);
            assert!(*mask_byte_len > 0);
        }
        other => panic!("expected PatchKind::Fill, got {other:?}"),
    }
    assert!(!app.ui.komaphone.quick_wheel.recent_colors.is_empty(), "committed shape should record recent color");

    // 4. Triangle Fill with Space reposition moves without panning camera and commits 1 atomic PatchKind::Fill.
    select_world_tool_kind(&mut app, WorldTool::Triangle);
    app.ui.world.shape = WorldShapeOptions { mode: WorldShapeMode::Fill, opacity: 1.0, corner_radius: 8.0, ..Default::default() };
    let cam_before = app.session.worlds.active.as_ref().unwrap().viewer.camera.clone();
    let tri_start = c + Vec2::new(-160.0, -60.0);
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(tri_start),
            Event::PointerButton { pos: tri_start, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::SHIFT },
            Event::PointerMoved(tri_start + Vec2::new(100.0, 40.0)),
            Event::Key { key: Key::Space, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::SHIFT },
            Event::PointerMoved(tri_start + Vec2::new(125.0, 65.0)),
            Event::Key { key: Key::Space, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::SHIFT },
            Event::PointerButton { pos: tri_start + Vec2::new(125.0, 65.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::SHIFT },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert_eq!(active.viewer.camera, cam_before, "Space mid-drag must reposition triangle, not pan");
    assert_eq!(active.display.patches.len(), 2, "msg={:?}", app.ui.world.message);
    let p2 = active.display.patches.values().find(|p| p.patch.id != p1_id).unwrap();
    let p2_id = p2.patch.id;
    let ratio = p2.patch.height / p2.patch.width;
    assert!((ratio - 0.866).abs() < 0.05, "Shift equilateral triangle ratio h/w={ratio:.3}");

    // 5. Ellipse dashed outline commits 1 atomic PatchKind::Fill, and Undo hides it in 1 step.
    select_world_tool_kind(&mut app, WorldTool::Ellipse);
    app.ui.world.shape =
        WorldShapeOptions { mode: WorldShapeMode::Outline, stroke_width: 8.0, opacity: 0.85, style: WorldLineStyle::Dashed, ..Default::default() };
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![
            Event::PointerMoved(c + Vec2::new(40.0, -40.0)),
            Event::PointerButton { pos: c + Vec2::new(40.0, -40.0), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE },
            Event::PointerMoved(c + Vec2::new(180.0, 50.0)),
            Event::PointerButton { pos: c + Vec2::new(180.0, 50.0), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE },
        ],
    );
    t += 0.05;
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert_eq!(active.display.patches.len(), 3, "msg={:?}", app.ui.world.message);
    let p3_id = active.display.patches.values().find(|p| p.patch.id != p1_id && p.patch.id != p2_id).unwrap().patch.id;
    assert!(app.run("komaphone.world.undo", json!({})).is_ok());
    step_until_idle(&mut app, &mut t);
    let active = app.session.worlds.active.as_ref().unwrap();
    assert!(!active.display.patches.get(&p3_id).unwrap().visible, "1-step undo must hide ellipse patch");
    assert!(active.display.patches.get(&p2_id).unwrap().visible);
    assert!(active.display.patches.get(&p1_id).unwrap().visible);

    // 6. Hidden and locked layers refuse starting a shape draft.
    assert!(app.run("komaphone.world.setLayerHidden", json!({ "layer": 0, "hidden": true })).is_ok());
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![Event::PointerMoved(c), Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    t += 0.05;
    assert!(app.ui.world.shape_draft.is_none());
    assert_eq!(app.ui.world.message.as_deref(), Some("This layer is hidden in your view"));

    assert!(app.run("komaphone.world.setLayerHidden", json!({ "layer": 0, "hidden": false })).is_ok());
    assert!(app.run("komaphone.world.updateLayer", json!({ "layer": 0, "locked": true })).is_ok());
    run_world_frame(
        &mut app,
        &ctx,
        size,
        t,
        vec![Event::PointerMoved(c), Event::PointerButton { pos: c, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE }],
    );
    assert!(app.ui.world.shape_draft.is_none());
    assert_eq!(app.ui.world.message.as_deref(), Some("Layer is locked"));
}

#[cfg(not(target_arch = "wasm32"))]
mod visual_captures {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn visuals_dir() -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../log/k7/v022-visuals");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn artifact_copy_dir() -> Option<PathBuf> {
        let dir = PathBuf::from(r"C:\Users\taddy\.gemini\antigravity\brain\9dd367fb-c789-4281-ae94-15d8117738eb");
        dir.is_dir().then_some(dir)
    }

    fn copy_if_1x(path: &std::path::Path, name: &str, density: f32) {
        if (density - 1.0).abs() < 1e-3
            && let Some(art) = artifact_copy_dir()
        {
            std::fs::copy(path, art.join(name)).unwrap();
        }
    }

    fn settle_world(harness: &mut egui_kittest::Harness<'_, PhotocraftApp>) {
        for _ in 0..80 {
            harness.run_steps(2);
            let st = harness.state();
            if st.world_render.rendered_revision.is_some()
                && !st.world_render.preparing
                && !st.world_render.stats.is_refining
                && st.world_render.stats.anim_pending_tiles == 0
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        harness.run_steps(4);
    }

    fn spawn_world_harness(
        world: WorldState,
        me: OwnerId,
        dev: DeviceId,
        density: f32,
        active_layer: u8,
        hidden_layers: u8,
        tool: WorldTool,
    ) -> (egui_kittest::Harness<'static, PhotocraftApp>, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let worlds_path = tmp.path().join("worlds.sqlite");
        let cid = world.canvas;
        let home = coordinates::home(cid);
        let summary = CanvasSummary {
            canvas: cid,
            owner: me,
            name: world.name.clone(),
            initial_name: world.name.clone(),
            revision: world.revision,
            epoch: 1,
            updated_ms: 1_795_200_000_000,
            import_origin: None,
        };
        let world_arc = Arc::new(world);
        let harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1280.0, 720.0))
            .with_pixels_per_point(density)
            .with_max_steps(32)
            .wgpu()
            .wgpu_setup(eframe::egui_wgpu::WgpuSetup::without_display_handle())
            .build_eframe(move |cc| {
                PhotocraftApp::setup_context(&cc.egui_ctx, crate::theme::ThemeKind::Studio);
                let mut session = Session::new();
                session.enable_worlds(worlds_path.clone(), Default::default()).unwrap();
                session.world_open(cid).unwrap();
                session.worlds.account = Some(Account { endpoint: "https://creative.example.invalid".into(), profile: me, device: dev });
                session.worlds.items = vec![summary.clone()];
                session.worlds.people = vec![Person { profile: me, display_name: "You".into() }];
                session.worlds.members = vec![Member { profile: me, owner: true }];
                session.worlds.active = Some(Canvas {
                    info: summary,
                    canonical: Arc::clone(&world_arc),
                    display: world_arc,
                    pending: 0,
                    viewer: Viewer { camera: home, bookmarks: vec![], review: None, active_layer, hidden_layers },
                    notice: None,
                });
                session.tools.foreground = [0.14, 0.56, 0.88, 1.0];
                session.tools.background = [0.96, 0.72, 0.16, 1.0];
                let mut app = PhotocraftApp::new(session, Services::default());
                app.ui.komaphone.enabled = true;
                app.ui.komaphone.studio_mode = tool == WorldTool::Blender;
                app.ui.world.open = true;
                select_world_tool_kind(&mut app, tool);
                if let Some(state) = cc.wgpu_render_state.as_ref() {
                    app.set_wgpu(state.clone());
                }
                app
            });
        (harness, tmp)
    }

    #[test]
    fn creative_headless_wgpu_visual_captures_1x_and_2x() {
        let _lock = photocraft_testkit::gpu_lock();
        let me = owner_id(90);
        let dev = device_id(90);

        for (density, tag) in [(1.0f32, "1x"), (2.0f32, "2x")] {
            // =========================================================================
            // Scene 01: 8-Layer Panel (custom names, reordered stack, opacity 65%,
            // locked layer, 2 locally hidden layers + header badge, per-layer erase)
            // =========================================================================
            {
                let cid = canvas_id(101);
                let mut world = WorldState::new(cid, me, "Layers Studio".into()).unwrap();
                let custom = [
                    (0u8, "Background Sky", 1.0f32, false),
                    (1, "Color Wash", 0.85, false),
                    (2, "Shading", 0.65, false),
                    (3, "Lineart", 1.0, false),
                    (4, "Highlights", 0.90, false),
                    (5, "Draft Notes", 1.0, false),
                    (6, "Foreground", 1.0, false),
                    (7, "Annotations", 1.0, false),
                ];
                let mut op_seq = 1u128;
                for (layer, name, opacity, locked) in custom {
                    let exp = world.layers_revision;
                    apply_op(
                        &mut world,
                        op_seq,
                        me,
                        dev,
                        Edit::UpdateLayer {
                            layer,
                            name: name.into(),
                            opacity,
                            locked,
                            blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                            lock_alpha: false,
                            expected_revision: exp,
                        },
                    );
                    op_seq += 1;
                }
                // Reorder: place Lineart (3) above Highlights (4).
                let exp = world.layers_revision;
                apply_op(&mut world, op_seq, me, dev, Edit::ReorderLayers { order: [0, 1, 2, 4, 3, 5, 6, 7], expected_revision: exp });
                op_seq += 1;

                // Layer 0 (Background Sky): broad sky wash behind the green hill, then lock Layer 0!
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::AddStroke { stroke: make_layer_stroke(cid, 1, me, 0, vec![[-260.0, -35.0], [260.0, -35.0]], 220.0, [0.46, 0.74, 0.96, 1.0], false) },
                );
                op_seq += 1;
                let exp = world.layers_revision;
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::UpdateLayer {
                        layer: 0,
                        name: "Background Sky".into(),
                        opacity: 1.0,
                        locked: true,
                        blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                        lock_alpha: false,
                        expected_revision: exp,
                    },
                );
                op_seq += 1;
                // Layer 1 (Color Wash): emerald hill + per-layer eraser notch (leaves sky intact!).
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::AddStroke { stroke: make_layer_stroke(cid, 2, me, 1, vec![[-260.0, 20.0], [260.0, 20.0]], 120.0, [0.20, 0.72, 0.44, 1.0], false) },
                );
                op_seq += 1;
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::AddStroke { stroke: make_layer_stroke(cid, 3, me, 1, vec![[0.0, -40.0], [0.0, 70.0]], 42.0, [1.0, 1.0, 1.0, 1.0], true) },
                );
                op_seq += 1;
                // Layer 2 (Shading @ 65%): purple shadow arc.
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::AddStroke {
                        stroke: make_layer_stroke(cid, 4, me, 2, vec![[-180.0, 80.0], [0.0, -20.0], [180.0, 80.0]], 52.0, [0.42, 0.16, 0.62, 1.0], false),
                    },
                );
                op_seq += 1;
                // Layer 3 (Lineart): crisp dark ink curve on top.
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::AddStroke {
                        stroke: make_layer_stroke(
                            cid,
                            5,
                            me,
                            3,
                            vec![[-210.0, 90.0], [-40.0, -110.0], [110.0, 60.0], [220.0, -70.0]],
                            12.0,
                            [0.10, 0.10, 0.14, 1.0],
                            false,
                        ),
                    },
                );
                op_seq += 1;
                // Layer 5 & 7 (hidden locally): loud red scribble that must NOT appear when hidden!
                apply_op(
                    &mut world,
                    op_seq,
                    me,
                    dev,
                    Edit::AddStroke { stroke: make_layer_stroke(cid, 6, me, 5, vec![[-240.0, -140.0], [240.0, 140.0]], 36.0, [0.95, 0.10, 0.10, 1.0], false) },
                );

                // Select Shading (layer 2, 65% opacity) as active layer, hide layers 5 and 7 locally ("2 hidden").
                let hidden_mask = (1u8 << 5) | (1u8 << 7);
                let (mut harness, _tmp) = spawn_world_harness(world, me, dev, density, 2, hidden_mask, WorldTool::Brush);
                settle_world(&mut harness);
                harness.state_mut().session.worlds.error = None;
                harness.run_steps(2);
                // When the right dock is collapsed, the bottom-right HUD shows the active-layer badge (`world.hud.layer`).
                crate::komaphone_world::set_right_dock_visible(harness.state_mut(), false);
                harness.run_steps(2);
                assert!(komaphone_workspace::control_rect(&harness.ctx, "world.activeLayerBadge").is_some(), "{tag}: expected active layer badge");
                // Open the right dock to inspect the 8-layer stack and the "2 hidden" recovery chip beneath it.
                crate::komaphone_world::set_right_dock_visible(harness.state_mut(), true);
                harness.state_mut().ui.komaphone.dock.splits = crate::komaphone_presets::DockSplits { color: 0.22, layers: 0.56 };
                harness.run_steps(2);
                assert!(komaphone_workspace::control_rect(&harness.ctx, "world.hiddenLayersBadge").is_some(), "{tag}: expected 2 hidden badge");
                let shot = harness.render().unwrap();
                assert_eq!(shot.width(), (1280.0 * density) as u32);
                assert_eq!(shot.height(), (720.0 * density) as u32);
                let name = format!("01-layers-panel-{tag}.png");
                let out = visuals_dir().join(&name);
                shot.save(&out).unwrap();
                copy_if_1x(&out, &name, density);
            }

            // =========================================================================
            // Scene 02: Studio Brush Controls + Brush Settings (F5) with Blender UI removed
            // =========================================================================
            {
                let cid = canvas_id(102);
                let mut world = WorldState::new(cid, me, "Studio Brush Capture".into()).unwrap();
                let bars = [
                    (-150.0, [0.90, 0.18, 0.20, 1.0], [0.14, 0.42, 0.90, 1.0]),
                    (-75.0, [0.94, 0.62, 0.10, 1.0], [0.10, 0.64, 0.58, 1.0]),
                    (0.0, [0.84, 0.18, 0.64, 1.0], [0.22, 0.78, 0.24, 1.0]),
                    (75.0, [0.56, 0.22, 0.86, 1.0], [0.96, 0.82, 0.16, 1.0]),
                    (150.0, [0.14, 0.34, 0.82, 1.0], [0.94, 0.36, 0.14, 1.0]),
                ];
                let mut sid = 1u128;
                for &(y, left_col, right_col) in &bars {
                    apply_op(
                        &mut world,
                        sid,
                        me,
                        dev,
                        Edit::AddStroke { stroke: make_layer_stroke(cid, sid, me, 0, vec![[-540.0, y], [-340.0, y]], 52.0, left_col, false) },
                    );
                    sid += 1;
                    apply_op(
                        &mut world,
                        sid,
                        me,
                        dev,
                        Edit::AddStroke { stroke: make_layer_stroke(cid, sid, me, 0, vec![[-310.0, y], [-110.0, y]], 52.0, right_col, false) },
                    );
                    sid += 1;
                }
                let (mut harness, _tmp) = spawn_world_harness(world, me, dev, density, 0, 0, WorldTool::Blender);
                harness.state_mut().ui.world.sidebar_collapsed = true;
                harness.state_mut().run("tools.setBrush", json!({"preset": "Blender Rake"})).unwrap();
                harness.state_mut().ui.panels.brush_settings = true;
                harness.state_mut().ui.world.message = None;
                harness.state_mut().session.worlds.error = None;
                settle_world(&mut harness);
                assert_eq!(harness.state().ui.world.tool, WorldTool::Brush);
                assert!(harness.state().session.tools.brush.smudge.is_none());
                assert!(komaphone_workspace::control_rect(&harness.ctx, "world.tool.blender").is_none());
                assert!(komaphone_workspace::control_rect(&harness.ctx, "brushSettings.colorSmudge.enable").is_none());
                let shot = harness.render().unwrap();
                let name = format!("02-studio-brush-settings-{tag}.png");
                let out = visuals_dir().join(&name);
                shot.save(&out).unwrap();
                copy_if_1x(&out, &name, density);
            }

            // =========================================================================
            // Scene 03: Paint Bucket Closed Fill + "Area isn't closed on screen" Notice
            // =========================================================================
            {
                let cid = canvas_id(103);
                let mut world = WorldState::new(cid, me, "Paint Bucket Studio".into()).unwrap();
                // Left closed diamond outline.
                let closed = make_layer_stroke(
                    cid,
                    1,
                    me,
                    0,
                    vec![[-180.0, -100.0], [-70.0, 0.0], [-180.0, 100.0], [-290.0, 0.0], [-180.0, -100.0]],
                    14.0,
                    [0.10, 0.12, 0.18, 1.0],
                    false,
                );
                // Right open C-shape outline.
                let open =
                    make_layer_stroke(cid, 2, me, 0, vec![[210.0, -90.0], [90.0, -90.0], [90.0, 90.0], [210.0, 90.0]], 14.0, [0.10, 0.12, 0.18, 1.0], false);
                apply_op(&mut world, 1, me, dev, Edit::AddStroke { stroke: closed });
                apply_op(&mut world, 2, me, dev, Edit::AddStroke { stroke: open });

                let (mut harness, _tmp) = spawn_world_harness(world, me, dev, density, 0, 0, WorldTool::Fill);
                harness.state_mut().run("tools.setColors", json!({"foreground": [0.12, 0.72, 0.64, 1.0]})).unwrap();
                settle_world(&mut harness);
                let draw_rect = komaphone_workspace::control_rect(&harness.ctx, "world.drawing").unwrap();
                let center = draw_rect.center();

                // Click inside closed diamond -> fills cleanly!
                let closed_seed = Pos2::new(center.x - 180.0, center.y);
                harness.hover_at(closed_seed);
                harness.step();
                harness.event(Event::PointerButton { pos: closed_seed, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
                harness.event(Event::PointerButton { pos: closed_seed, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
                settle_world(&mut harness);
                assert_eq!(harness.state().session.worlds.active.as_ref().unwrap().display.patches.len(), 1);

                // Click inside open C-shape -> surfaces "Area isn't closed on screen" cleanly with ZERO new edit!
                let open_seed = Pos2::new(center.x + 150.0, center.y);
                harness.hover_at(open_seed);
                harness.step();
                harness.event(Event::PointerButton { pos: open_seed, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
                harness.event(Event::PointerButton { pos: open_seed, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
                harness.run_steps(4);
                harness.state_mut().session.worlds.error = None;
                harness.run_steps(2);
                assert_eq!(harness.state().ui.world.message.as_deref(), Some("Area isn't closed on screen"));
                assert_eq!(harness.state().session.worlds.active.as_ref().unwrap().display.patches.len(), 1);

                let shot = harness.render().unwrap();
                let name = format!("03-paint-bucket-and-unclosed-{tag}.png");
                let out = visuals_dir().join(&name);
                shot.save(&out).unwrap();
                copy_if_1x(&out, &name, density);
            }

            // =========================================================================
            // Scene 04: Eyedropper (I) Tool Active + Picked Foreground Swatch Matching Stroke
            // =========================================================================
            {
                let cid = canvas_id(104);
                let mut world = WorldState::new(cid, me, "Eyedropper Palette".into()).unwrap();
                let coral = [0.94, 0.28, 0.42, 1.0];
                let indigo = [0.22, 0.28, 0.86, 1.0];
                let gold = [0.96, 0.74, 0.14, 1.0];
                let mint = [0.14, 0.78, 0.56, 1.0];
                for (i, (y, col)) in [(-120.0, indigo), (-40.0, coral), (40.0, gold), (120.0, mint)].into_iter().enumerate() {
                    apply_op(
                        &mut world,
                        i as u128 + 1,
                        me,
                        dev,
                        Edit::AddStroke { stroke: make_layer_stroke(cid, i as u128 + 1, me, 0, vec![[-220.0, y], [220.0, y]], 56.0, col, false) },
                    );
                }
                let (mut harness, _tmp) = spawn_world_harness(world, me, dev, density, 0, 0, WorldTool::Eyedropper);
                harness.state_mut().run("tools.setColors", json!({"foreground": [0.1, 0.1, 0.1, 1.0]})).unwrap();
                settle_world(&mut harness);
                let draw_rect = komaphone_workspace::control_rect(&harness.ctx, "world.drawing").unwrap();
                let pick_pt = Pos2::new(draw_rect.center().x, draw_rect.center().y - 40.0);
                harness.hover_at(pick_pt);
                harness.step();
                harness.event(Event::PointerButton { pos: pick_pt, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
                harness.event(Event::PointerButton { pos: pick_pt, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
                harness.run_steps(4);
                harness.state_mut().session.worlds.error = None;
                harness.run_steps(2);
                let fg = harness.state().session.tools.foreground;
                assert!((fg[0] - coral[0]).abs() < 0.04 && (fg[1] - coral[1]).abs() < 0.04 && (fg[2] - coral[2]).abs() < 0.04, "{tag}: picked fg={fg:?}");

                let shot = harness.render().unwrap();
                let name = format!("04-eyedropper-{tag}.png");
                let out = visuals_dir().join(&name);
                shot.save(&out).unwrap();
                copy_if_1x(&out, &name, density);
            }
        }
    }

    #[test]
    #[ignore = "Opt-in visual verification; set KOMAPHONE_LINE_SCREENSHOT_DIR to capture PNGs"]
    fn capture_world_line_tool_visuals() {
        let Some(dir) = std::env::var_os("KOMAPHONE_LINE_SCREENSHOT_DIR").map(PathBuf::from) else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        let _lock = photocraft_testkit::gpu_lock();
        let me = owner_id(91);
        let dev = device_id(91);
        let cid = canvas_id(109);
        let world = WorldState::new(cid, me, "Line Tool QA".into()).unwrap();
        let (mut harness, _tmp) = spawn_world_harness(world, me, dev, 1.0, 0, 0, WorldTool::Line);
        harness.state_mut().ui.komaphone.studio_mode = true;
        settle_world(&mut harness);
        let draw = komaphone_workspace::control_rect(&harness.ctx, "world.drawing").unwrap();
        let c = draw.center();

        let drag = |h: &mut egui_kittest::Harness<'_, PhotocraftApp>, a: Pos2, b: Pos2, mods: Modifiers, release: bool| {
            h.hover_at(a);
            h.step();
            h.event(Event::PointerButton { pos: a, button: PointerButton::Primary, pressed: true, modifiers: mods });
            h.step();
            h.event(Event::ModifiersChanged(mods));
            h.event(Event::PointerMoved(b));
            h.step();
            if release {
                h.event(Event::PointerButton { pos: b, button: PointerButton::Primary, pressed: false, modifiers: mods });
                h.run_steps(6);
            }
        };

        // 1. Solid round semi-transparent line (2-point Stroke).
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.12, 0.45, 0.85, 1.0] })).unwrap();
        harness.state_mut().ui.world.line =
            WorldLineOptions { weight: 14.0, opacity: 0.55, style: WorldLineStyle::Solid, cap: WorldLineCap::Round, ..Default::default() };
        drag(&mut harness, c + Vec2::new(-300.0, -140.0), c + Vec2::new(140.0, -140.0), Modifiers::SHIFT, true);

        // 2. Flat-capped solid line.
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.16, 0.18, 0.22, 1.0] })).unwrap();
        harness.state_mut().ui.world.line =
            WorldLineOptions { weight: 10.0, opacity: 1.0, style: WorldLineStyle::Solid, cap: WorldLineCap::Flat, ..Default::default() };
        drag(&mut harness, c + Vec2::new(-300.0, -70.0), c + Vec2::new(140.0, -70.0), Modifiers::SHIFT, true);

        // 3. Dashed line with end concave arrowhead at 75% opacity.
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.85, 0.26, 0.30, 1.0] })).unwrap();
        harness.state_mut().ui.world.line = WorldLineOptions {
            weight: 6.0,
            opacity: 0.75,
            style: WorldLineStyle::Dashed,
            cap: WorldLineCap::Flat,
            arrow_start: false,
            arrow_end: true,
            arrow_width: 26.0,
            arrow_length: 30.0,
            arrow_concavity: 30.0,
        };
        drag(&mut harness, c + Vec2::new(-300.0, 0.0), c + Vec2::new(140.0, 0.0), Modifiers::SHIFT, true);

        // 4. Dotted double-arrow.
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.18, 0.62, 0.42, 1.0] })).unwrap();
        harness.state_mut().ui.world.line = WorldLineOptions {
            weight: 7.0,
            opacity: 1.0,
            style: WorldLineStyle::Dotted,
            cap: WorldLineCap::Round,
            arrow_start: true,
            arrow_end: true,
            arrow_width: 24.0,
            arrow_length: 26.0,
            arrow_concavity: 0.0,
        };
        drag(&mut harness, c + Vec2::new(-300.0, 70.0), c + Vec2::new(140.0, 70.0), Modifiers::SHIFT, true);

        // Clear any synthetic offline error toast and settle tiles.
        let disp = &harness.state().session.worlds.active.as_ref().unwrap().display;
        assert_eq!(disp.strokes.len(), 1, "expected 1 stroke line; msg={:?}", harness.state().ui.world.message);
        assert_eq!(disp.patches.len(), 3, "expected 3 patch lines; msg={:?}", harness.state().ui.world.message);
        harness.state_mut().session.worlds.error = None;
        harness.state_mut().ui.world.message = None;
        settle_world(&mut harness);

        // Active live rubber-band arrow drag snapped at 45° with readout.
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.56, 0.30, 0.82, 1.0] })).unwrap();
        harness.state_mut().ui.world.line = WorldLineOptions {
            weight: 6.0,
            opacity: 0.8,
            style: WorldLineStyle::Solid,
            cap: WorldLineCap::Round,
            arrow_start: false,
            arrow_end: true,
            arrow_width: 26.0,
            arrow_length: 28.0,
            arrow_concavity: 20.0,
        };
        drag(&mut harness, c + Vec2::new(200.0, 110.0), c + Vec2::new(340.0, -35.0), Modifiers::SHIFT, false);
        assert!(harness.state().ui.world.line_draft.is_some(), "expected live line_draft during preview screenshot");
        harness.render().unwrap().save(dir.join("01-line-studio-preview.png")).unwrap();

        // Cancel drag, open Studio Arrows popover.
        harness.event(Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.run_steps(3);
        let arrows_r = komaphone_workspace::control_rect(&harness.ctx, "world.line.arrows").unwrap();
        harness.hover_at(arrows_r.center());
        harness.step();
        harness.event(Event::PointerButton { pos: arrows_r.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
        harness.event(Event::PointerButton { pos: arrows_r.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
        harness.run_steps(3);
        harness.render().unwrap().save(dir.join("02-line-studio-arrows-popover.png")).unwrap();

        // Switch to Simple Mode, open compact options popover.
        harness.event(Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.run_steps(2);
        harness.state_mut().ui.komaphone.studio_mode = false;
        harness.run_steps(4);
        let style_r = komaphone_workspace::control_rect(&harness.ctx, "world.line.style").unwrap();
        harness.hover_at(style_r.center());
        harness.step();
        harness.event(Event::PointerButton { pos: style_r.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
        harness.event(Event::PointerButton { pos: style_r.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
        harness.run_steps(3);
        harness.render().unwrap().save(dir.join("03-line-simple-options.png")).unwrap();
    }

    #[test]
    #[ignore = "Opt-in visual verification; set KOMAPHONE_SHAPE_SCREENSHOT_DIR to capture PNGs"]
    fn capture_world_shape_tool_visuals() {
        let Some(dir) = std::env::var_os("KOMAPHONE_SHAPE_SCREENSHOT_DIR").map(PathBuf::from) else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        let _lock = photocraft_testkit::gpu_lock();
        let me = owner_id(92);
        let dev = device_id(92);
        let cid = canvas_id(110);
        let world = WorldState::new(cid, me, "Shape Tools QA".into()).unwrap();
        let (mut harness, _tmp) = spawn_world_harness(world, me, dev, 1.0, 0, 0, WorldTool::Rectangle);
        harness.state_mut().ui.komaphone.studio_mode = true;
        settle_world(&mut harness);
        let draw = komaphone_workspace::control_rect(&harness.ctx, "world.drawing").unwrap();
        let c = draw.center();

        let drag = |h: &mut egui_kittest::Harness<'_, PhotocraftApp>, a: Pos2, b: Pos2, mods: Modifiers, release: bool| {
            h.hover_at(a);
            h.step();
            h.event(Event::PointerButton { pos: a, button: PointerButton::Primary, pressed: true, modifiers: mods });
            h.step();
            h.event(Event::ModifiersChanged(mods));
            h.event(Event::PointerMoved(b));
            h.step();
            if release {
                h.event(Event::PointerButton { pos: b, button: PointerButton::Primary, pressed: false, modifiers: mods });
                h.run_steps(6);
            }
        };

        // 1. Rounded Rectangle outline (cobalt blue).
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.14, 0.44, 0.84, 1.0] })).unwrap();
        harness.state_mut().ui.world.shape = WorldShapeOptions {
            mode: WorldShapeMode::Outline,
            stroke_width: 8.0,
            opacity: 1.0,
            style: WorldLineStyle::Solid,
            join: WorldShapeJoin::Miter,
            corner_radius: 16.0,
        };
        drag(&mut harness, c + Vec2::new(-320.0, -150.0), c + Vec2::new(-160.0, -20.0), Modifiers::NONE, true);

        // 2. Filled square at 65% opacity overlapping the rectangle.
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.92, 0.56, 0.16, 1.0] })).unwrap();
        harness.state_mut().ui.world.shape = WorldShapeOptions { mode: WorldShapeMode::Fill, opacity: 0.65, corner_radius: 0.0, ..Default::default() };
        drag(&mut harness, c + Vec2::new(-210.0, -70.0), c + Vec2::new(-90.0, -20.0), Modifiers::SHIFT, true);

        // 3. Filled equilateral Triangle (emerald).
        select_world_tool_kind(harness.state_mut(), WorldTool::Triangle);
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.18, 0.64, 0.44, 1.0] })).unwrap();
        harness.state_mut().ui.world.shape = WorldShapeOptions { mode: WorldShapeMode::Fill, opacity: 0.9, corner_radius: 8.0, ..Default::default() };
        drag(&mut harness, c + Vec2::new(-30.0, -140.0), c + Vec2::new(110.0, -60.0), Modifiers::SHIFT, true);

        // 4. Dashed Ellipse outline (crimson) + solid filled Circle (lavender).
        select_world_tool_kind(harness.state_mut(), WorldTool::Ellipse);
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.84, 0.24, 0.30, 1.0] })).unwrap();
        harness.state_mut().ui.world.shape =
            WorldShapeOptions { mode: WorldShapeMode::Outline, stroke_width: 6.0, opacity: 1.0, style: WorldLineStyle::Dashed, ..Default::default() };
        drag(&mut harness, c + Vec2::new(150.0, -140.0), c + Vec2::new(330.0, -20.0), Modifiers::NONE, true);

        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.54, 0.32, 0.80, 1.0] })).unwrap();
        harness.state_mut().ui.world.shape = WorldShapeOptions { mode: WorldShapeMode::Fill, opacity: 0.8, ..Default::default() };
        drag(&mut harness, c + Vec2::new(240.0, 90.0), c + Vec2::new(305.0, 115.0), Modifiers::SHIFT | Modifiers::ALT, true);

        assert_eq!(harness.state().session.worlds.active.as_ref().unwrap().display.patches.len(), 5, "msg={:?}", harness.state().ui.world.message);
        harness.state_mut().session.worlds.error = None;
        harness.state_mut().ui.world.message = None;
        settle_world(&mut harness);

        // 5. Active live rubber-band Triangle outline drag with Shift+Alt readout pill.
        select_world_tool_kind(harness.state_mut(), WorldTool::Triangle);
        harness.state_mut().run("tools.setColors", json!({ "foreground": [0.16, 0.18, 0.22, 1.0] })).unwrap();
        harness.state_mut().ui.world.shape = WorldShapeOptions {
            mode: WorldShapeMode::Outline,
            stroke_width: 7.0,
            opacity: 1.0,
            style: WorldLineStyle::Solid,
            join: WorldShapeJoin::Miter,
            corner_radius: 0.0,
        };
        drag(&mut harness, c + Vec2::new(40.0, 100.0), c + Vec2::new(115.0, 130.0), Modifiers::SHIFT | Modifiers::ALT, false);
        assert!(harness.state().ui.world.shape_draft.is_some());
        harness.render().unwrap().save(dir.join("01-shapes-gallery-and-preview.png")).unwrap();

        // 6. Cancel drag, switch to Rectangle, open Style & Corners popover.
        harness.event(Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.run_steps(3);
        select_world_tool_kind(harness.state_mut(), WorldTool::Rectangle);
        harness.run_steps(3);
        let style_r = komaphone_workspace::control_rect(&harness.ctx, "world.shape.style").unwrap();
        harness.hover_at(style_r.center());
        harness.step();
        harness.event(Event::PointerButton { pos: style_r.center(), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE });
        harness.event(Event::PointerButton { pos: style_r.center(), button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
        harness.run_steps(3);
        harness.render().unwrap().save(dir.join("02-shapes-style-popover.png")).unwrap();

        // 7. Light theme (`ProLight`) with Ellipse tool in Fill mode.
        harness.event(Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
        harness.run_steps(2);
        select_world_tool_kind(harness.state_mut(), WorldTool::Ellipse);
        harness.state_mut().ui.world.shape.mode = WorldShapeMode::Fill;
        harness.state_mut().ui.theme = crate::theme::ThemeKind::ProLight;
        PhotocraftApp::setup_context(&harness.ctx, crate::theme::ThemeKind::ProLight);
        harness.run_steps(4);
        harness.render().unwrap().save(dir.join("03-shapes-fill-mode-light.png")).unwrap();
    }
}
