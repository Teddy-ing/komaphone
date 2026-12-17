//! Wave 3 headless UI integration regression tests covering the `Simple | Studio` toggle,
//! mid-stroke guard & lossless switching, Simple Mode (`84 px` rail w/ vertical Size/Opacity
//! sliders, `36 px` quick-brush bar, `268 px` right sidebar w/ `"FX"` badge & Party Round card),
//! Studio Mode (`50 px` compact SVG rail, `38 px` single-row options bar w/ inline 5-pill Blender
//! strip, `284 px` `Color | Swatches` dock), Krita-style Quick Wheel (Solo, Party, Shared Canvas,
//! sticky dismiss with zero stray dot, radial flick, recent colors, and `Advanced` untouched),
//! Shared Canvas Wave 3 parity (`62 px` constant toolbar, inline Blender + Tune popover, and
//! `Alt+Right-drag` brush resize without breaking `Alt+Left-click` eyedropper), plus opt-in
//! full-window offscreen wgpu PNG screenshot capture.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape, TextureId, Vec2, pos2, vec2};
use egui_kittest::kittest::Queryable;
use photocraft_color::BlendMode;
use photocraft_doc::LayerId;
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::room::{Assignment, AssignmentView, MemberView, Phase, Reference, RoomView};
use photocraft_engine::party::{AssetHash, AssetRef, AssignmentId, DeviceId, GameId, Mode, Participant, ParticipantId, ProjectId, RoomId};
use photocraft_engine::rooms::corpse::{BAND_HEIGHT, SEAM_HEIGHT, WIDTH as CORPSE_WIDTH};
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Person},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::canvas::ViewXform;
use photocraft_ui_egui::komaphone_corpse::CorpseHeightDrag;
use photocraft_ui_egui::komaphone_quick_wheel::{self, QuickWheelTarget};
use photocraft_ui_egui::komaphone_studio;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::WorldTool;
use photocraft_ui_egui::state::ColorPanelMode;
use photocraft_ui_egui::theme::ThemeKind;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Wave3Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://komaphone.tedsoftware.org";
const WINDOWS_CAPTION_WIDTH: f32 = 138.0;
const PARTY_BANNER_HEIGHT: f32 = 44.0;
const SOLO_HEADER_HEIGHT: f32 = 42.0;
const FOOTER_HEIGHT: f32 = 46.0;
const SIMPLE_RAIL_WIDTH: f32 = 84.0;
const SIMPLE_OPTIONS_HEIGHT: f32 = 36.0;
const SIMPLE_SIDEBAR_WIDTH: f32 = 268.0;
const STUDIO_RAIL_WIDTH: f32 = 50.0;
const STUDIO_OPTIONS_HEIGHT: f32 = 38.0;
const STUDIO_SIDEBAR_WIDTH: f32 = 284.0;
const WORLD_HEADER_HEIGHT: f32 = 44.0;
const WORLD_LEFT_RAIL_WIDTH: f32 = 44.0;

const SOLO_HEADER_IDS: &[&str] = &[
    "workspace.home",
    "workspace.workroom",
    "workspace.room",
    "workspace.gallery",
    "workspace.canvases",
    "workspace.worlds",
    "komaphone.project.new",
    "workspace.saveToGallery",
    "file.placeEmbedded",
    "edit.undo",
    "edit.redo",
    "workspace.advanced",
    "komaphone.mode.toggle",
    "account.pill",
];

const SIMPLE_BRUSH_IDS: &[&str] = &[
    "simple.brush.ink",
    "simple.brush.marker",
    "simple.brush.pencil",
    "simple.brush.soft",
    "simple.brush.airbrush",
    "simple.brush.blender",
    "simple.brush.eraser",
];

const STUDIO_ACTION_IDS: &[&str] = &["edit.freeTransform", "select.deselect", "view.fitOnScreen", "view.actualPixels"];

const STUDIO_BLENDER_IDS: &[&str] =
    &["studio.blender.blur", "studio.blender.basic", "studio.blender.knifeEdge", "studio.blender.texturedSoft", "studio.blender.rake", "studio.blender.tune"];

const WORLD_TOOL_IDS_SIMPLE: &[&str] =
    &["world.tool.brush", "world.tool.pencil", "world.tool.eraser", "world.tool.fill", "world.tool.eyedropper", "world.tool.pan"];

const WORLD_BLENDER_PRESET_IDS: &[&str] = &[
    "world.blender.preset.blur",
    "world.blender.preset.basic",
    "world.blender.preset.knifeEdge",
    "world.blender.preset.texturedSoft",
    "world.blender.preset.rake",
];

const WORLD_BLENDER_TUNE_IDS: &[&str] =
    &["world.blender.strength", "world.blender.blurStrength", "world.blender.radius", "world.blender.colorRate", "world.blender.allLayers"];

fn offline_update_stub() -> photocraft_engine::updates_cmds::CheckFn {
    Box::new(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(Ok(None));
        Ok(rx)
    })
}

fn drain_initial_room_worker(session: &mut Session) {
    session.rooms.status.paired = true;
    session.execute("komaphone.room.disconnect", json!({})).expect("pause room worker");
    let deadline = Instant::now() + Duration::from_secs(10);
    while session.rooms.busy() || session.rooms.status.paired {
        session.poll_rooms();
        assert!(Instant::now() < deadline, "timed out waiting for room worker disconnect");
        std::thread::sleep(Duration::from_millis(2));
    }
    session.poll_rooms();
}

fn build_harness(
    size: Vec2,
    wgpu: bool,
    with_local_projects: bool,
    with_rooms: bool,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
) -> (Wave3Harness, Option<tempfile::TempDir>) {
    let temp = if with_local_projects || with_rooms { Some(tempfile::tempdir().expect("create tempdir")) } else { None };
    let drafts_path = with_local_projects.then(|| temp.as_ref().expect("tempdir").path().join("drafts.sqlite3"));
    let rooms_path = with_rooms.then(|| temp.as_ref().expect("tempdir").path().join("rooms.sqlite3"));
    let mut builder = egui_kittest::Harness::builder().with_size(size).with_pixels_per_point(1.0).with_step_dt(1.0 / 60.0).with_max_steps(64);
    if wgpu {
        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        builder = builder.with_render_options(render_options).wgpu();
    }
    let mut harness = builder.build_eframe(move |cc| {
        let services = Services { check_updates: Some(offline_update_stub()), ..Services::default() };
        let mut session = Session::new();
        if let Some(path) = rooms_path {
            session.enable_rooms(path, Default::default()).expect("enable rooms");
            drain_initial_room_worker(&mut session);
        }
        if let Some(path) = drafts_path {
            session.enable_local_projects(path, Default::default()).expect("enable local projects");
            session.flush_local_projects(Duration::from_secs(20)).expect("flush initial local projects");
        }
        let mut app = PhotocraftApp::new(session, services);
        app.ui.komaphone.enabled = true;
        app.ui.tool = Tool::Brush;
        app.custom_titlebar = true;
        app.ui.theme = ThemeKind::ProMedium;
        app.ui.komaphone.home_gallery_requested = true;
        app.session.prefs.edit(|prefs| prefs.interface.language = "en".into());
        PhotocraftApp::setup_context(&cc.egui_ctx, app.ui.theme);
        if wgpu && let Some(rs) = cc.wgpu_render_state.as_ref() {
            app.set_wgpu(rs.clone());
        }
        configure(&mut app);
        app
    });
    harness.run_steps(6);
    (harness, temp)
}

fn viewport_rect(size: Vec2) -> Rect {
    Rect::from_min_size(Pos2::ZERO, size)
}

fn pointer_btn(harness: &mut Wave3Harness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut Wave3Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn click_control(harness: &mut Wave3Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.run_steps(4);
}

fn drag_primary(harness: &mut Wave3Harness, from: Pos2, to: Pos2) {
    pointer_btn(harness, from, PointerButton::Primary, true, Modifiers::NONE);
    let mid = from.lerp(to, 0.5);
    harness.event(Event::PointerMoved(mid));
    harness.step();
    harness.event(Event::PointerMoved(to));
    harness.step();
    pointer_btn(harness, to, PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(3);
}

fn double_click_pos(harness: &mut Wave3Harness, pos: Pos2) {
    click_pos(harness, pos);
    click_pos(harness, pos);
    harness.run_steps(4);
}

fn require_rect(ctx: &egui::Context, size: Vec2, id: &str) -> Rect {
    let rect = komaphone_workspace::control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    assert!(viewport_rect(size).contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    assert!(rect.width() > 4.0 && rect.height() > 4.0, "control `{id}` collapsed at {size:?}: {rect:?}");
    rect
}

fn assert_left_to_right(ctx: &egui::Context, size: Vec2, ids: &[&str], min_gap: f32) {
    let rects: Vec<(&str, Rect)> = ids.iter().map(|&id| (id, require_rect(ctx, size, id))).collect();
    for pair in rects.windows(2) {
        let (a_id, a) = pair[0];
        let (b_id, b) = pair[1];
        assert!(a.right() + min_gap <= b.left() + 0.05, "overlap/order error at {size:?}: `{a_id}` ({a:?}) vs `{b_id}` ({b:?})");
    }
}

fn assert_no_pairwise_overlap(ctx: &egui::Context, size: Vec2, ids: &[&str], allow_pairs: &[(&str, &str)]) {
    let rects: Vec<(&str, Rect)> = ids.iter().map(|&id| (id, require_rect(ctx, size, id))).collect();
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let (a_id, a) = rects[i];
            let (b_id, b) = rects[j];
            if allow_pairs.iter().any(|&(x, y)| (x == a_id && y == b_id) || (x == b_id && y == a_id)) {
                continue;
            }
            let inter = a.intersect(b);
            assert!(inter.width() <= 0.1 || inter.height() <= 0.1, "controls overlap at {size:?}: `{a_id}` ({a:?}) vs `{b_id}` ({b:?}) intersection={inter:?}");
        }
    }
}

fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn visit(shape: &Shape, out: &mut Vec<String>) {
        match shape {
            Shape::Text(text) => out.push(text.galley.text().to_owned()),
            Shape::Vec(list) => {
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

fn collect_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
    fn visit(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
        match shape {
            Shape::Text(text) => out.push((text.galley.text().to_owned(), text.visual_bounding_rect().intersect(clip))),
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

fn collect_colored_mesh_bounds(shapes: &[egui::epaint::ClippedShape]) -> Vec<Rect> {
    fn visit(shape: &Shape, out: &mut Vec<Rect>) {
        match shape {
            Shape::Mesh(mesh) if mesh.texture_id == TextureId::default() && mesh.vertices.len() >= 3 => {
                out.push(mesh.calc_bounds());
            }
            Shape::Vec(list) => {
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

fn read_active_layer_rgba(app: &PhotocraftApp) -> Vec<[f32; 4]> {
    let st = app.session.active().expect("active doc");
    let w = st.doc.size.width as i32;
    let h = st.doc.size.height as i32;
    let surface = st.doc.layer(st.active_layer.expect("active layer")).expect("layer").surface().expect("raster surface");
    let mut buf = vec![[0.0; 4]; (w * h) as usize];
    surface.read_rgba_into(photocraft_geom::Rect::new(0, 0, w, h), &mut buf);
    buf
}

fn open_solo_doc(app: &mut PhotocraftApp, width: u32, height: u32, background: &str) {
    app.run("file.new", json!({ "width": width, "height": height, "background": background })).expect("file.new");
    app.ui.komaphone.home_open = false;
    app.ui.tool = Tool::Brush;
}

fn setup_solo_with_fx_layers(app: &mut PhotocraftApp) -> (LayerId, LayerId) {
    open_solo_doc(app, 960, 720, "white");
    let base_id = app.session.active().expect("active").active_layer.expect("base layer");
    app.run("layer.new.layer", json!({ "name": "Ink Lines" })).expect("ink layer");
    let ink_id = app.session.active().expect("active").active_layer.expect("ink layer");
    app.run("layer.new.layer", json!({ "name": "Multiply Glow" })).expect("fx layer");
    let fx_id = app.session.active().expect("active").active_layer.expect("fx layer");
    app.run("layer.setProps", json!({ "layer": fx_id.0, "blend": "Multiply", "opacity": 0.72 })).expect("set multiply");
    app.run("layer.layerMask.revealAll", json!({})).expect("add layer mask");
    app.run("layer.layerStyle.colorOverlay", json!({ "color": "#4f86f7" })).expect("add effect");
    app.run("layer.select", json!({ "layer": ink_id.0 })).expect("select ink layer");
    let _ = base_id;
    (ink_id, fx_id)
}

fn paint_solo_sample_art(app: &mut PhotocraftApp) {
    let strokes = [
        json!({"points": [[180, 480], [320, 320], [480, 260], [660, 340], [780, 490]], "size": 46, "color": [0.24, 0.48, 0.72, 0.85], "seed": 21}),
        json!({"points": [[210, 520], [420, 430], [640, 450], [790, 540]], "size": 38, "color": [0.20, 0.58, 0.44, 0.90], "seed": 22}),
        json!({"points": [[640, 175], [642, 177]], "size": 74, "color": [0.95, 0.76, 0.34, 0.95], "seed": 23}),
        json!({"points": [[260, 490], [360, 355], [480, 295], [610, 365], [710, 490]], "size": 7, "color": [0.16, 0.19, 0.25, 1.0], "seed": 24}),
        json!({"points": [[330, 565], [470, 520], [560, 555], [640, 515]], "size": 6, "color": [0.16, 0.19, 0.25, 1.0], "seed": 25}),
    ];
    for stroke in strokes {
        let _ = app.session.execute("paint.stroke", stroke);
    }
}

fn current_unix_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

fn make_participant(index: u8, name: &str) -> Participant {
    Participant {
        id: ParticipantId::new(&format!("{:032x}", index + 1)).expect("participant id"),
        device: DeviceId::new(&format!("{:032x}", index + 11)).expect("device id"),
        display_name: name.into(),
    }
}

fn set_signed_in_profile(app: &mut PhotocraftApp, profile: Participant, connected: bool) {
    app.session.rooms.status = serde_json::from_value(json!({
        "hosted": true,
        "signed_in": true,
        "paired": true,
        "polling": true,
        "connected": connected,
        "pending": 0,
        "blocked": false,
        "endpoint": DEFAULT_ENDPOINT,
        "profile": {
            "id": profile.id.as_str(),
            "device": profile.device.as_str(),
            "display_name": profile.display_name,
        }
    }))
    .expect("valid signed-in rooms status");
}

fn make_seam_strip() -> Arc<RoomImage> {
    let w = CORPSE_WIDTH;
    let h = SEAM_HEIGHT;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let mut rgb = (242u8, 238u8, 230u8);
            if (fx - 0.5).abs() < 0.11 {
                rgb = if (fx - 0.5).abs() > 0.10 { (38, 42, 54) } else { (66, 108, 152) };
            }
            if (fx - 0.5).abs() < 0.055 {
                rgb = if (fx - 0.5).abs() > 0.047 { (38, 36, 42) } else { (214, 152, 82) };
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&[rgb.0, rgb.1, rgb.2, 255]);
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn setup_active_corpse_round(app: &mut PhotocraftApp, names: [&str; 3]) {
    let members: Vec<MemberView> =
        names.iter().enumerate().map(|(i, name)| MemberView { participant: make_participant(i as u8, name), connected: true, ready: true }).collect();
    let actor = members[0].participant.clone();
    let game = GameId::new(&"7".repeat(32)).expect("game id");
    let assignment =
        Assignment { id: AssignmentId { game, chain: 2, round: 1 }, player: actor.id, project: ProjectId::new(&format!("{:032x}", 501)).expect("project") };
    let seam_asset = AssetRef { hash: AssetHash::new(&format!("{:064x}", 201)).expect("hash"), bytes: 2048 };
    let room = RoomView {
        id: RoomId::new(&"b".repeat(32)).expect("room id"),
        revision: 12,
        epoch: 2,
        phase: Phase::Drawing,
        round: 1,
        mode: Mode::ExquisiteCorpse,
        timer_ms: Some(300_000),
        moderator: actor.id,
        members,
        waiting: vec![],
        paused: None,
        deadline_ms: Some(current_unix_ms().saturating_add(165_000)),
        assignment: Some(AssignmentView {
            assignment: assignment.clone(),
            submitted: false,
            reference: Some(Reference::Seam { image: seam_asset, width: CORPSE_WIDTH, height: SEAM_HEIGHT }),
        }),
        reveal: vec![],
    };
    set_signed_in_profile(app, actor, true);
    app.session.rooms.status.room = Some(room);
    app.session.rooms.media.reconcile(&app.session.rooms.status);
    app.session.rooms.media.images.insert(seam_asset.hash, make_seam_strip());
    app.ui.rooms.auto_opened_assignment = Some(assignment.id);
    app.ui.rooms.round_cue = None;
    app.ui.rooms.open = false;
    app.ui.rooms.ref_drawer_open = false;
    app.session.open_room_draft().expect("open room draft");
    app.session.flush_local_projects(Duration::from_secs(20)).expect("flush room draft");
    assert_eq!(app.session.active().expect("room draft").doc.size.height, BAND_HEIGHT);
}

fn hex32(n: u128) -> String {
    format!("{n:032x}")
}

fn make_world_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush;
    brush.size = size;
    brush.hardness = 0.92;
    brush.opacity = color[3];
    brush.color = color;
    brush.seed = 900 + id as u64;
    let sb = to_stroke_brush(&brush, 1.0, false).expect("stroke brush");
    Stroke {
        id: StrokeId::new(&hex32(0xD000 + id)).expect("stroke id"),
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
    }
}

fn apply_world_op(world: &mut WorldState, op_id: u128, author: OwnerId, device: WorldDeviceId, action: Edit) {
    let rev = world.revision + 1;
    let seq = world.next_sequence(device).expect("seq");
    world
        .apply(&AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex32(0xE000 + op_id)).expect("op id"),
                canvas: world.canvas,
                author,
                device,
                sequence: seq,
                authority_epoch: 1,
                action,
            },
        })
        .expect("apply world op");
}

struct WorldFixture<'a> {
    name: &'a str,
    collapsed: bool,
    locked_layer0: bool,
    hidden_layers: u8,
    display_name: &'a str,
    with_strokes: bool,
    worlds_path: Option<PathBuf>,
}

fn setup_world_canvas(app: &mut PhotocraftApp, cfg: WorldFixture<'_>) {
    let WorldFixture { name, collapsed, locked_layer0, hidden_layers, display_name, with_strokes, worlds_path } = cfg;
    let owner = OwnerId::new(&hex32(0xB001)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0xC001)).expect("device");
    let cid = CanvasId::new(&hex32(0xA001)).expect("canvas");
    let mut world = WorldState::new(cid, owner, name.into()).expect("world state");
    let mut op = 1u128;
    let exp = world.layers_revision;
    apply_world_op(
        &mut world,
        op,
        owner,
        dev,
        Edit::UpdateLayer { layer: 0, name: "Detailed Foreground Lineart".into(), opacity: 1.0, locked: locked_layer0, expected_revision: exp },
    );
    op += 1;
    if with_strokes {
        for (layer, pts, size, color) in [
            (1u8, vec![[-260.0, -30.0], [260.0, -30.0]], 190.0, [0.45, 0.72, 0.94, 1.0]),
            (1u8, vec![[-260.0, 60.0], [260.0, 60.0]], 130.0, [0.22, 0.68, 0.44, 1.0]),
            (2u8, vec![[-160.0, 40.0], [0.0, -70.0], [160.0, 40.0]], 48.0, [0.86, 0.36, 0.24, 1.0]),
            (2u8, vec![[-120.0, -10.0], [120.0, -10.0]], 26.0, [0.95, 0.78, 0.28, 1.0]),
        ] {
            apply_world_op(&mut world, op, owner, dev, Edit::AddStroke { stroke: make_world_stroke(cid, op, owner, layer, pts, size, color) });
            op += 1;
        }
    }
    if let Some(path) = worlds_path {
        app.session.enable_worlds(path, Default::default()).expect("enable worlds");
        app.session.world_open(cid).expect("world open");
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
    app.session.worlds.people = vec![Person { profile: owner, display_name: display_name.into() }];
    app.session.worlds.members = vec![Member { profile: owner, owner: true }];
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer { camera: coordinates::home(cid), bookmarks: vec![], review: None, active_layer: if locked_layer0 { 0 } else { 2 }, hidden_layers },
        notice: None,
    });
    set_signed_in_profile(app, make_participant(0, display_name), true);
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = collapsed;
}

fn solo_canvas_center(app: &PhotocraftApp, doc_xy: [f32; 2]) -> Pos2 {
    let xf = ViewXform::active(app).expect("active ViewXform");
    let p = xf.to_screen(doc_xy[0], doc_xy[1]);
    Pos2::new(p.x, p.y)
}

// ========================================================================= 1. Mode Toggle, Mid-Stroke Guard & Lossless Switching

fn assert_mode_toggle_headers_at_size(size: Vec2) {
    let caption_left = size.x - WINDOWS_CAPTION_WIDTH;

    // 1a. Solo header (captions + long display name) and default Simple Mode.
    let (harness, _tmp) = build_harness(size, false, false, false, |app| {
        open_solo_doc(app, 640, 480, "white");
        set_signed_in_profile(app, make_participant(0, "BartholomewTheThirdLong"), true);
    });
    assert!(!harness.state().ui.komaphone.studio_mode, "Simple Mode must be default");
    for id in SOLO_HEADER_IDS {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= 0.0 && r.bottom() <= SOLO_HEADER_HEIGHT + 0.5, "solo `{id}` outside header at {size:?}: {r:?}");
        assert!(r.right() <= caption_left + 0.05, "solo `{id}` hits captions at {size:?}: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, SOLO_HEADER_IDS, -0.05);
    assert_left_to_right(&harness.ctx, size, &["komaphone.mode.simple", "komaphone.mode.studio"], 0.0);

    // 1b. Party Banner (44 px, 3 players + timer + Corpse presets).
    let (harness, _tmp) = build_harness(size, false, true, true, |app| {
        setup_active_corpse_round(app, ["BartholomewLong", "ClementineLong", "AlexandriaLong"]);
    });
    let party_ids = [
        "party.backToRoom",
        "corpse.preset.256",
        "corpse.preset.512",
        "corpse.preset.1024",
        "party.refDrawer.toggle",
        "komaphone.mode.toggle",
        "komaphone.room.submit",
        "account.pill",
    ];
    for id in party_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= 0.0 && r.bottom() <= PARTY_BANNER_HEIGHT + 0.5, "party `{id}` outside 44px banner at {size:?}: {r:?}");
        assert!(r.right() <= caption_left + 0.05, "party `{id}` hits captions at {size:?}: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, &party_ids, -0.05);
    assert_left_to_right(&harness.ctx, size, &["komaphone.mode.simple", "komaphone.mode.studio"], 0.0);

    // 1c. Shared Canvas `world-heading` (Option B 44 px header; collapsed dock + locked + hidden layers + long display name).
    let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
        setup_world_canvas(
            app,
            WorldFixture {
                name: "Very Long Collaborative Canvas Name",
                collapsed: true,
                locked_layer0: true,
                hidden_layers: 0b0000_0110,
                display_name: "BartholomewTheThirdLong",
                with_strokes: false,
                worlds_path: None,
            },
        );
    });
    let world_ids = ["world.home", "world.canvasMenu", "world.syncPill", "komaphone.mode.toggle", "world.share", "account.pill"];
    for id in world_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= 0.0 && r.bottom() <= WORLD_HEADER_HEIGHT + 0.5, "world `{id}` outside header at {size:?}: {r:?}");
        assert!(r.right() <= caption_left + 0.05, "world `{id}` hits captions at {size:?}: {r:?}");
    }
    assert_eq!(require_rect(&harness.ctx, size, "world.activeName"), require_rect(&harness.ctx, size, "world.canvasMenu"));
    assert_left_to_right(&harness.ctx, size, &world_ids, -0.05);
    assert_left_to_right(&harness.ctx, size, &["komaphone.mode.simple", "komaphone.mode.studio"], 0.0);
    // Active-layer quick popover lives in the bottom-right spatial HUD while the right dock is hidden.
    let hud_layer = require_rect(&harness.ctx, size, "world.hud.layer");
    assert_eq!(require_rect(&harness.ctx, size, "world.activeLayerBadge"), hud_layer);
    assert!(hud_layer.top() > size.y * 0.5 && hud_layer.right() <= size.x, "world.hud.layer must sit in bottom-right HUD: {hud_layer:?}");
    // Solo Drawing (`world.return`) and Local Canvases (`world.local`) live inside the Canvas Gallery modal (`world.canvasMenu`).
    click_control(&mut harness, size, "world.canvasMenu");
    require_rect(&harness.ctx, size, "world.return");
    require_rect(&harness.ctx, size, "world.local");
}

#[test]
fn mode_toggle_headers_guard_and_lossless_switching() {
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        assert_mode_toggle_headers_at_size(size);
    }

    // 1d. Mid-stroke guard: `live_stroke`, `editing_in_progress`, `brush_resize`, `world.unfinished()`.
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
        open_solo_doc(app, 640, 480, "white");
    });
    assert!(komaphone_studio::can_switch_mode(harness.state()));

    // Active `live_stroke` on Solo canvas blocks switching.
    let c = solo_canvas_center(harness.state(), [320.0, 240.0]);
    pointer_btn(&mut harness, c, PointerButton::Primary, true, Modifiers::NONE);
    harness.event(Event::PointerMoved(c + vec2(20.0, 10.0)));
    harness.step();
    assert!(!komaphone_studio::can_switch_mode(harness.state()), "active live_stroke must block mode switch");
    komaphone_studio::set_studio_mode(harness.state_mut(), true);
    assert!(!harness.state().ui.komaphone.studio_mode, "set_studio_mode must refuse during live_stroke");
    pointer_btn(&mut harness, c + vec2(20.0, 10.0), PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(3);
    assert!(komaphone_studio::can_switch_mode(harness.state()), "guard clears after stroke release");

    // Active `editing_in_progress` (corpse height drag) blocks switching.
    let doc_id = harness.state().session.active().expect("doc").doc.id;
    harness.state_mut().ui.rooms.corpse_view.height_drag = Some(CorpseHeightDrag {
        doc_id,
        start_height: 480,
        safe_min: 128,
        preview_height: 480,
        grab_offset_doc_y_tenths: 0,
        clamped_by_artwork: false,
        clamped_by_limit: None,
    });
    assert!(!komaphone_studio::can_switch_mode(harness.state()), "editing_in_progress must block mode switch");
    harness.state_mut().ui.rooms.corpse_view.height_drag = None;
    assert!(komaphone_studio::can_switch_mode(harness.state()));

    // Active `brush_resize` on Solo canvas (`Alt+Right-drag`) blocks switching.
    pointer_btn(&mut harness, c, PointerButton::Secondary, true, Modifiers::ALT);
    harness.event(Event::ModifiersChanged(Modifiers::ALT));
    harness.event(Event::PointerMoved(c + vec2(18.0, 0.0)));
    harness.step();
    assert!(!komaphone_studio::can_switch_mode(harness.state()), "active brush_resize must block mode switch");
    pointer_btn(&mut harness, c + vec2(18.0, 0.0), PointerButton::Secondary, false, Modifiers::ALT);
    harness.event(Event::ModifiersChanged(Modifiers::NONE));
    harness.run_steps(3);
    assert!(komaphone_studio::can_switch_mode(harness.state()), "guard clears after brush_resize release");

    // Active `world.unfinished()` blocks switching.
    let (mut world_harness, _tmp) = build_harness(size, false, false, false, |app| {
        setup_world_canvas(
            app,
            WorldFixture {
                name: "Guard World",
                collapsed: false,
                locked_layer0: false,
                hidden_layers: 0,
                display_name: "Maya",
                with_strokes: false,
                worlds_path: None,
            },
        );
    });
    let wc = require_rect(&world_harness.ctx, size, "world.drawing").center();
    pointer_btn(&mut world_harness, wc, PointerButton::Primary, true, Modifiers::NONE);
    world_harness.event(Event::PointerMoved(wc + vec2(24.0, 12.0)));
    world_harness.step();
    assert!(!komaphone_studio::can_switch_mode(world_harness.state()), "world.unfinished() must block mode switch");
    komaphone_studio::set_studio_mode(world_harness.state_mut(), true);
    assert!(!world_harness.state().ui.komaphone.studio_mode);
    pointer_btn(&mut world_harness, wc + vec2(24.0, 12.0), PointerButton::Primary, false, Modifiers::NONE);
    world_harness.run_steps(2);
    // Without a worlds worker backing `komaphone.world.stroke`, the draft remains unfinished and still blocks switching.
    assert!(!komaphone_studio::can_switch_mode(world_harness.state()), "unsubmitted world draft must keep mode switch blocked");

    // 1e. Lossless switching: Studio -> Simple maps Lasso -> Brush without mutating brush size/opacity or layers/masks/blends/effects.
    let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
        setup_solo_with_fx_layers(app);
        app.ui.komaphone.studio_mode = true;
        app.run("tools.setBrush", json!({ "brush": { "size": 37.0, "opacity": 0.64, "hardness": 0.45 } })).expect("set brush");
    });
    let doc_before = harness.state().session.active().expect("doc").doc.clone();
    click_control(&mut harness, size, "tool.Lasso");
    assert_eq!(harness.state().ui.tool, Tool::Lasso);

    click_control(&mut harness, size, "komaphone.mode.simple");
    assert!(!harness.state().ui.komaphone.studio_mode);
    assert_eq!(harness.state().ui.tool, Tool::Brush, "Studio -> Simple must map Lasso to Brush");
    assert!((harness.state().session.tools.brush.size - 37.0).abs() < 1e-4, "brush size mutated on switch");
    assert!((harness.state().session.tools.brush.opacity - 0.64).abs() < 1e-4, "brush opacity mutated on switch");
    assert_eq!(harness.state().session.active().expect("doc").doc, doc_before, "document mutated entering Simple Mode");

    click_control(&mut harness, size, "komaphone.mode.studio");
    assert!(harness.state().ui.komaphone.studio_mode);
    let doc_after = &harness.state().session.active().expect("doc").doc;
    assert_eq!(doc_after, &doc_before, "document mutated returning to Studio Mode");
    let fx_layer = doc_after.layers.iter().find(|l| l.name == "Multiply Glow").expect("fx layer preserved");
    assert_eq!(fx_layer.blend, BlendMode::Multiply);
    assert!(fx_layer.mask.is_some());
    assert!(!fx_layer.effects.items.is_empty());
}

// ========================================================================= 2. Simple Mode

fn assert_simple_mode_at_size(size: Vec2) {
    let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
        setup_solo_with_fx_layers(app);
    });
    assert!(!harness.state().ui.komaphone.studio_mode);

    // 84 px left rail: 6 tools visible & clickable; Studio-only tools forgotten; NO S/M/L dots or left color swatches.
    let mut rail_ids = Vec::new();
    for &(tool, label) in komaphone_studio::SIMPLE_TOOLS {
        let id = format!("tool.{label}");
        let r = require_rect(&harness.ctx, size, &id);
        assert!(r.left() >= 0.0 && r.right() <= SIMPLE_RAIL_WIDTH + 0.5, "`{id}` outside 84px rail at {size:?}: {r:?}");
        click_control(&mut harness, size, &id);
        assert_eq!(harness.state().ui.tool, tool, "clicking `{id}` failed at {size:?}");
        rail_ids.push(id);
    }
    click_control(&mut harness, size, "tool.Brush");

    for forbidden in ["tool.Lasso", "tool.Zoom", "tool.Select", "studio.color.fg", "studio.color.bg", "studio.color.swap", "edit.freeTransform"] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, forbidden).is_none(), "`{forbidden}` leaked into Simple Mode at {size:?}");
    }
    let left_texts: Vec<String> = collect_text_rects(&harness.output().shapes)
        .into_iter()
        .filter(|(_, r)| r.right() <= SIMPLE_RAIL_WIDTH + 1.0 && r.top() > 70.0)
        .map(|(t, _)| t)
        .collect();
    for forbidden_txt in ["S", "M", "L"] {
        assert!(!left_texts.iter().any(|t| t == forbidden_txt), "legacy S/M/L dot `{forbidden_txt}` present in Simple rail: {left_texts:?}");
    }

    // Vertical Size & Opacity sliders inside 84 px rail, respond to drag, double-click resets (20 px / 100%).
    let size_r = require_rect(&harness.ctx, size, "simple.slider.size");
    let opac_r = require_rect(&harness.ctx, size, "simple.slider.opacity");
    assert!(size_r.right() <= SIMPLE_RAIL_WIDTH + 0.5 && opac_r.right() <= SIMPLE_RAIL_WIDTH + 0.5);
    assert!(size_r.bottom() <= size.y - FOOTER_HEIGHT + 0.5 && opac_r.bottom() <= size.y - FOOTER_HEIGHT + 0.5);
    assert!(size_r.height() > size_r.width() && opac_r.height() > opac_r.width(), "sliders must be vertical");
    let rail_refs: Vec<&str> = rail_ids.iter().map(String::as_str).chain(["simple.slider.size", "simple.slider.opacity"]).collect();
    assert_no_pairwise_overlap(&harness.ctx, size, &rail_refs, &[]);

    drag_primary(&mut harness, pos2(size_r.center().x, size_r.bottom() - 8.0), pos2(size_r.center().x, size_r.top() + size_r.height() * 0.25));
    let dragged_size = harness.state().session.tools.brush.size;
    assert!(dragged_size > 100.0, "dragging size slider upward must raise brush size at {size:?}, got {dragged_size}");
    double_click_pos(&mut harness, size_r.center());
    assert!(
        (harness.state().session.tools.brush.size - 20.0).abs() < 0.5,
        "double-click size must reset to 20 px, got {}",
        harness.state().session.tools.brush.size
    );

    drag_primary(&mut harness, pos2(opac_r.center().x, opac_r.top() + 8.0), pos2(opac_r.center().x, opac_r.top() + opac_r.height() * 0.75));
    let dragged_opac = harness.state().session.tools.brush.opacity;
    assert!(dragged_opac < 0.5, "dragging opacity slider downward must lower opacity at {size:?}, got {dragged_opac}");
    double_click_pos(&mut harness, opac_r.center());
    assert!(
        (harness.state().session.tools.brush.opacity - 1.0).abs() < 0.02,
        "double-click opacity must reset to 100%, got {}",
        harness.state().session.tools.brush.opacity
    );

    // 36 px quick-brush bar (`simple.brush.*` + `brush.presets`) switches real brushes cleanly.
    let mut bar_ids: Vec<&str> = SIMPLE_BRUSH_IDS.to_vec();
    bar_ids.push("brush.presets");
    let bar_top = SOLO_HEADER_HEIGHT;
    let bar_bottom = SOLO_HEADER_HEIGHT + SIMPLE_OPTIONS_HEIGHT;
    for &id in &bar_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= bar_top - 0.5 && r.bottom() <= bar_bottom + 0.5, "`{id}` outside 36px bar at {size:?}: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, &bar_ids, 2.0);
    click_control(&mut harness, size, "simple.brush.ink");
    let ink_preset = harness.state().session.tools.current_preset.clone();
    click_control(&mut harness, size, "simple.brush.soft");
    let soft_preset = harness.state().session.tools.current_preset.clone();
    assert_ne!(ink_preset, soft_preset, "clicking Ink vs Soft quick-brush must switch preset");
    click_control(&mut harness, size, "simple.brush.blender");
    assert!(harness.state().session.tools.brush.smudge.is_some(), "Blender quick-brush must activate smudge");
    click_control(&mut harness, size, "simple.brush.eraser");
    assert_eq!(harness.state().ui.tool, Tool::Eraser);

    // Fill, Eyedropper, and Pan rows render cleanly inside the same 36 px bar.
    click_control(&mut harness, size, "tool.Fill");
    for id in ["simple.fill.tolerance", "simple.fill.contiguous"] {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= bar_top - 0.5 && r.bottom() <= bar_bottom + 0.5, "fill `{id}` outside 36px bar: {r:?}");
    }
    click_control(&mut harness, size, "tool.Pick color");
    let pick_texts = collect_shape_texts(&harness.output().shapes);
    assert!(pick_texts.iter().any(|t| t.contains("sample color")), "missing Eyedropper hint text");
    click_control(&mut harness, size, "tool.Pan");
    let fit_r = require_rect(&harness.ctx, size, "view.fitOnScreen");
    assert!(fit_r.top() >= bar_top - 0.5 && fit_r.bottom() <= bar_bottom + 0.5, "Pan fit view outside 36px bar: {fit_r:?}");

    assert_simple_sidebar_at_size(&harness, size);
}

fn assert_simple_sidebar_at_size(harness: &Wave3Harness, size: Vec2) {
    // 268 px right sidebar: Color Wheel mesh, Swatches, slim Layers with `"FX"` badge; NO Party Round card in Solo.
    let side_left = size.x - SIMPLE_SIDEBAR_WIDTH;
    let meshes = collect_colored_mesh_bounds(&harness.output().shapes);
    assert!(meshes.iter().any(|r| r.left() >= side_left - 1.0 && r.width() >= 60.0), "missing Color Wheel mesh in Simple sidebar at {size:?}");
    for id in ["layers.menu", "simple.layer.add", "simple.layer.up", "simple.layer.down", "simple.layer.delete", "simple.layer.opacity"] {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= side_left - 1.0 && r.right() <= size.x + 0.5, "sidebar `{id}` outside 268px panel at {size:?}: {r:?}");
        assert!(r.bottom() <= size.y - FOOTER_HEIGHT + 0.5, "sidebar `{id}` overflowed footer at {size:?}: {r:?}");
    }
    let side_texts: Vec<String> =
        collect_text_rects(&harness.output().shapes).into_iter().filter(|(_, r)| r.left() >= side_left - 1.0).map(|(t, _)| t).collect();
    for expected in ["Color", "Swatches", "Layers", "FX", "Multiply Glow"] {
        assert!(side_texts.iter().any(|t| t == expected), "missing `{expected}` in Simple sidebar at {size:?}: {side_texts:?}");
    }
    assert!(!side_texts.iter().any(|t| t.contains("Rd 2:") || t.contains("Exquisite Corpse")), "Party Round card must be omitted in Solo Simple");
}

#[test]
fn simple_mode_layout_sliders_quick_brushes_and_sidebar() {
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        assert_simple_mode_at_size(size);
    }

    // Party mode Simple sidebar includes compact Round card above Color Wheel AND keeps Layers visible above the footer.
    let size = vec2(1280.0, 720.0);
    let (harness, _tmp) = build_harness(size, false, true, true, |app| {
        setup_active_corpse_round(app, ["Maya", "Alex", "Sam"]);
    });
    let side_left = size.x - SIMPLE_SIDEBAR_WIDTH;
    let side_texts = collect_text_rects(&harness.output().shapes);
    let card_title =
        side_texts.iter().find(|(t, r)| r.left() >= side_left && t == "Exquisite Corpse · Rd 2: Torso").map(|(_, r)| *r).expect("missing Party Round card");
    let color_hdr = side_texts.iter().find(|(t, r)| r.left() >= side_left && t == "Color").map(|(_, r)| *r).expect("missing Color heading");
    assert!(card_title.bottom() < color_hdr.top(), "Round card must sit above Color heading");
    let party_layers_menu = require_rect(&harness.ctx, size, "layers.menu");
    let party_layers_opac = require_rect(&harness.ctx, size, "simple.layer.opacity");
    assert!(party_layers_menu.bottom() <= size.y - FOOTER_HEIGHT + 0.5, "Party Simple layers header clipped by footer: {party_layers_menu:?}");
    assert!(
        party_layers_opac.bottom() <= size.y - FOOTER_HEIGHT - 24.0,
        "Party Simple layers list has no room for layer rows above footer: {party_layers_opac:?}"
    );
}

// ========================================================================= 3. Studio Mode

#[test]
fn studio_mode_rail_options_bar_blender_strip_and_dock() {
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
            setup_solo_with_fx_layers(app);
            app.ui.komaphone.studio_mode = true;
            app.run("tools.setBrush", json!({ "preset": "Hard Round" })).expect("Hard Round");
        });
        assert!(harness.state().ui.komaphone.studio_mode);

        // 50 px left SVG icon rail: all 14 TOOLS + 4 actions + fg/bg/swap fit with zero clipping/overflow.
        let rail_bottom_limit = size.y - FOOTER_HEIGHT;
        let mut all_rail: Vec<String> = komaphone_workspace::TOOLS.iter().map(|(_, label)| format!("tool.{label}")).collect();
        assert_eq!(all_rail.len(), 14);
        all_rail.extend(STUDIO_ACTION_IDS.iter().map(|s| (*s).to_owned()));
        all_rail.extend(["studio.color.fg", "studio.color.bg", "studio.color.swap"].into_iter().map(str::to_owned));
        for id in &all_rail {
            let r = require_rect(&harness.ctx, size, id);
            assert!(r.left() >= 0.0 && r.right() <= STUDIO_RAIL_WIDTH + 0.5, "`{id}` outside 50px rail at {size:?}: {r:?}");
            assert!(
                r.top() >= SOLO_HEADER_HEIGHT + STUDIO_OPTIONS_HEIGHT - 0.5 && r.bottom() <= rail_bottom_limit + 0.5,
                "`{id}` clipped vertically in 50px rail at {size:?}: {r:?}"
            );
        }
        let rail_refs: Vec<&str> = all_rail.iter().map(String::as_str).collect();
        assert_no_pairwise_overlap(&harness.ctx, size, &rail_refs, &[("studio.color.fg", "studio.color.bg")]);

        // 38 px single-row options bar (standard Brush).
        let bar_top = SOLO_HEADER_HEIGHT;
        let bar_bottom = SOLO_HEADER_HEIGHT + STUDIO_OPTIONS_HEIGHT;
        let std_ids = ["brush.presets", "studio.brush.size", "studio.brush.opacity", "studio.brush.hardness", "studio.brush.smoothing", "brush.settings"];
        for id in std_ids {
            let r = require_rect(&harness.ctx, size, id);
            assert!(r.top() >= bar_top - 0.5 && r.bottom() <= bar_bottom + 0.5, "studio `{id}` outside 38px bar at {size:?}: {r:?}");
        }
        assert_left_to_right(&harness.ctx, size, &std_ids, 0.0);
        let canvas_top_before = harness.state().last_canvas_rect.top();
        let rail_top_before = require_rect(&harness.ctx, size, "tool.Brush").top();

        // Activating Blender (`Blender Basic`) renders inline 5-pill strip & `Tune` popover inside exact same 38 px height (zero jump).
        harness.state_mut().run("tools.setBrush", json!({ "preset": "Blender Basic" })).expect("Blender Basic");
        harness.run_steps(4);
        let canvas_top_after = harness.state().last_canvas_rect.top();
        let rail_top_after = require_rect(&harness.ctx, size, "tool.Brush").top();
        assert!((canvas_top_before - canvas_top_after).abs() < 0.01, "Studio options bar jumped on Blender: {canvas_top_before} vs {canvas_top_after}");
        assert!((rail_top_before - rail_top_after).abs() < 0.01, "Studio rail shifted on Blender: {rail_top_before} vs {rail_top_after}");
        let mut blender_row = vec!["brush.presets", "studio.brush.size", "studio.brush.opacity"];
        blender_row.extend_from_slice(STUDIO_BLENDER_IDS);
        blender_row.push("brush.settings");
        for &id in &blender_row {
            let r = require_rect(&harness.ctx, size, id);
            assert!(r.top() >= bar_top - 0.5 && r.bottom() <= bar_bottom + 0.5, "blender `{id}` outside 38px bar at {size:?}: {r:?}");
        }
        assert_left_to_right(&harness.ctx, size, &blender_row, 0.0);
        assert!(komaphone_workspace::control_rect(&harness.ctx, "studio.brush.hardness").is_none());
        assert!(komaphone_workspace::control_rect(&harness.ctx, "studio.brush.smoothing").is_none());

        click_control(&mut harness, size, "studio.blender.tune");
        let tune_texts = collect_shape_texts(&harness.output().shapes);
        for expected in ["Strength", "Blur", "Radius", "Color", "All layers"] {
            assert!(tune_texts.iter().any(|t| t == expected), "missing `{expected}` in Studio Tune popover: {tune_texts:?}");
        }
        harness.key_press(Key::Escape);
        harness.run_steps(2);

        // 284 px right dock: `Color | Swatches` segmented tab, Wheel/Cube switch, and full Layers (`layers.menu`).
        let dock_left = size.x - STUDIO_SIDEBAR_WIDTH;
        for id in ["studio.sidebar.color", "studio.sidebar.swatches", "studio.sidebar.colorMode", "layers.menu"] {
            let r = require_rect(&harness.ctx, size, id);
            assert!(r.left() >= dock_left - 2.0 && r.right() <= size.x + 0.5, "dock `{id}` outside 284px dock at {size:?}: {r:?}");
        }
        assert_left_to_right(&harness.ctx, size, &["studio.sidebar.color", "studio.sidebar.swatches"], 0.0);
        assert!(!harness.state().ui.komaphone.studio_swatches_tab);
        let initial_mode = harness.state().ui.color_panel.mode;
        click_control(&mut harness, size, "studio.sidebar.colorMode");
        let toggled_mode = harness.state().ui.color_panel.mode;
        assert_ne!(initial_mode, toggled_mode, "Wheel/Cube toggle must change ColorPanelMode");
        assert!(matches!(toggled_mode, ColorPanelMode::ColorWheel | ColorPanelMode::HueCube));
        // Ensure Layers panel footer stays strictly above the bottom status bar in ColorWheel mode (guards against f64 fill_id / ScrollArea overflow).
        if harness.state().ui.color_panel.mode != ColorPanelMode::ColorWheel {
            click_control(&mut harness, size, "studio.sidebar.colorMode");
        }
        assert_eq!(harness.state().ui.color_panel.mode, ColorPanelMode::ColorWheel);
        for footer_label in ["Create a new layer", "Delete layer"] {
            let r = harness.get_by_label(footer_label).rect();
            assert!(
                r.bottom() <= rail_bottom_limit + 0.5,
                "Studio ColorWheel `{footer_label}` footer button overlaps status bar at {size:?}: {r:?} (limit={rail_bottom_limit})"
            );
        }
        click_control(&mut harness, size, "studio.sidebar.swatches");
        assert!(harness.state().ui.komaphone.studio_swatches_tab);
        assert!(komaphone_workspace::control_rect(&harness.ctx, "studio.sidebar.colorMode").is_none(), "colorMode hides on Swatches tab");
        click_control(&mut harness, size, "studio.sidebar.color");
        assert!(!harness.state().ui.komaphone.studio_swatches_tab);
    }
}

// ========================================================================= 4. Krita-Style Quick Wheel

fn assert_quick_wheel_controls_clamped(ctx: &egui::Context, size: Vec2) -> Rect {
    let panel = require_rect(ctx, size, "quickWheel.panel");
    for i in 0..8 {
        let r = require_rect(ctx, size, &format!("quickWheel.slot.{i}"));
        assert!(panel.expand(1.0).contains_rect(r), "slot.{i} outside quickWheel.panel: {r:?} vs {panel:?}");
    }
    for i in 0..6 {
        let r = require_rect(ctx, size, &format!("quickWheel.recent.{i}"));
        assert!(panel.expand(1.0).contains_rect(r), "recent.{i} outside quickWheel.panel: {r:?} vs {panel:?}");
    }
    for id in ["quickWheel.size", "quickWheel.opacity", "quickWheel.allBrushes"] {
        let r = require_rect(ctx, size, id);
        assert!(panel.expand(1.0).contains_rect(r), "`{id}` outside quickWheel.panel: {r:?} vs {panel:?}");
    }
    panel
}

#[test]
fn quick_wheel_solo_party_corners_flick_recent_colors_and_advanced_untouched() {
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
        open_solo_doc(app, 256, 256, "transparent");
        app.ui.komaphone.studio_mode = true;
        app.run("tools.setColors", json!({ "foreground": [0.9, 0.2, 0.2, 1.0] })).expect("fg");
        app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 24.0, "hardness": 1.0, "opacity": 1.0 } })).expect("brush");
    });

    let pixels_initial = read_active_layer_rgba(harness.state());
    assert!(pixels_initial.iter().all(|p| p[3] == 0.0), "blank canvas must start transparent");

    // 4a. Edge-clamping near `(20, 20)` and `(1260, 700)`.
    for corner in [[20.0, 20.0], [1260.0, 700.0]] {
        let ctx = harness.ctx.clone();
        komaphone_quick_wheel::open(harness.state_mut(), &ctx, corner, QuickWheelTarget::Document);
        harness.run_steps(3);
        let panel = assert_quick_wheel_controls_clamped(&harness.ctx, size);
        assert!(
            panel.left() >= 7.0 && panel.top() >= 7.0 && panel.right() <= size.x - 7.0 && panel.bottom() <= size.y - 7.0,
            "corner {corner:?} not clamped: {panel:?}"
        );
        harness.key_press(Key::Escape);
        harness.run_steps(2);
        assert!(!harness.state().ui.komaphone.quick_wheel.open);
    }

    // 4b. Plain right-click short tap -> sticky open; primary click outside -> closes with ZERO stray dot!
    let center = solo_canvas_center(harness.state(), [128.0, 128.0]);
    pointer_btn(&mut harness, center, PointerButton::Secondary, true, Modifiers::NONE);
    assert!(harness.state().ui.komaphone.quick_wheel.open, "RMB press must open Quick Wheel");
    pointer_btn(&mut harness, center, PointerButton::Secondary, false, Modifiers::NONE);
    harness.run_steps(2);
    assert!(harness.state().ui.komaphone.quick_wheel.open, "short RMB tap must remain sticky open");
    assert!(!harness.state().ui.komaphone.quick_wheel.rmb_held);
    let panel = assert_quick_wheel_controls_clamped(&harness.ctx, size);

    // Pick a canvas pixel guaranteed to be outside the Quick Wheel bounding box.
    let outside = solo_canvas_center(harness.state(), [24.0, 24.0]);
    let outside = if panel.contains(outside) {
        // Zoom is fit-to-screen, so pick a point strictly left of the circle inside the canvas rect (or top-left corner).
        let canvas = harness.state().last_canvas_rect;
        let cand = pos2(canvas.left() + 24.0, canvas.top() + 24.0);
        assert!(!panel.contains(cand), "test canvas corner still inside panel: {cand:?} vs {panel:?}");
        cand
    } else {
        outside
    };
    click_pos(&mut harness, outside);
    harness.run_steps(3);
    assert!(!harness.state().ui.komaphone.quick_wheel.open, "primary click outside must close Quick Wheel");
    assert!(!komaphone_quick_wheel::should_block_canvas_press(harness.state()), "dismiss guard must clear after release");
    assert_eq!(read_active_layer_rgba(harness.state()), pixels_initial, "dismissing Quick Wheel painted a stray pixel!");

    // 4c. Radial flick: RMB press + drag > 12 pt toward slot 2 (Pencil, angle 0 -> right) + RMB release.
    assert_eq!(harness.state().ui.tool, Tool::Brush);
    pointer_btn(&mut harness, center, PointerButton::Secondary, true, Modifiers::NONE);
    let flick_to = center + vec2(48.0, 0.0);
    harness.event(Event::PointerMoved(flick_to));
    harness.step();
    assert!(harness.state().ui.komaphone.quick_wheel.flicked);
    pointer_btn(&mut harness, flick_to, PointerButton::Secondary, false, Modifiers::NONE);
    harness.run_steps(3);
    assert!(!harness.state().ui.komaphone.quick_wheel.open, "radial flick release must close Quick Wheel");
    assert_eq!(harness.state().ui.tool, Tool::Pencil, "flicking right (slot 2) must select Pencil");

    // 4d. Escape closes without changing state.
    let snap_tool = harness.state().ui.tool;
    let snap_brush = harness.state().session.tools.brush.clone();
    let snap_fg = harness.state().session.tools.foreground;
    pointer_btn(&mut harness, center, PointerButton::Secondary, true, Modifiers::NONE);
    pointer_btn(&mut harness, center, PointerButton::Secondary, false, Modifiers::NONE);
    harness.run_steps(2);
    assert!(harness.state().ui.komaphone.quick_wheel.open);
    harness.key_press(Key::Escape);
    harness.run_steps(2);
    assert!(!harness.state().ui.komaphone.quick_wheel.open);
    assert_eq!(harness.state().ui.tool, snap_tool);
    assert_eq!(harness.state().session.tools.brush, snap_brush);
    assert_eq!(harness.state().session.tools.foreground, snap_fg);

    // 4e. Picking color on the wheel updates foreground and records recent_colors (deduped, capped at 6).
    pointer_btn(&mut harness, center, PointerButton::Secondary, true, Modifiers::NONE);
    pointer_btn(&mut harness, center, PointerButton::Secondary, false, Modifiers::NONE);
    harness.run_steps(2);
    let wheel_center = Pos2::from(harness.state().ui.komaphone.quick_wheel.center);
    harness.state_mut().ui.komaphone.quick_wheel.recent_colors.clear();
    // Sample 7 distinct hues around the hue ring (radius 64 is midway between HUE_INNER_R=56 and HUE_OUTER_R=72).
    // Offset by +0.5 so step 0 does not land on `[0.9, 0.2, 0.2]`'s existing 0° red hue.
    for k in 0..7 {
        let angle = (k as f32 + 0.5) * (std::f32::consts::TAU / 7.0);
        let p = wheel_center + vec2(angle.cos(), -angle.sin()) * 64.0;
        let prev_fg = harness.state().session.tools.foreground;
        click_pos(&mut harness, p);
        harness.run_steps(2);
        let next_fg = harness.state().session.tools.foreground;
        assert_ne!(next_fg, prev_fg, "clicking hue ring step {k} must update foreground color");
    }
    assert_eq!(harness.state().ui.komaphone.quick_wheel.recent_colors.len(), 6, "recent_colors must cap at 6");
    let newest = harness.state().ui.komaphone.quick_wheel.recent_colors[0];
    // Re-click the exact same hue spot (step 6): must deduplicate, keeping length 6 and newest at index 0.
    let dup_angle = 6.5 * (std::f32::consts::TAU / 7.0);
    let dup_p = wheel_center + vec2(dup_angle.cos(), -dup_angle.sin()) * 64.0;
    click_pos(&mut harness, dup_p);
    harness.run_steps(2);
    assert_eq!(harness.state().ui.komaphone.quick_wheel.recent_colors.len(), 6, "duplicate color must dedupe");
    assert_eq!(harness.state().ui.komaphone.quick_wheel.recent_colors[0], newest);

    // 4f. `quickWheel.allBrushes` closes Quick Wheel and opens `app.ui.brush_picker`.
    assert!(harness.state().ui.brush_picker.is_none());
    click_control(&mut harness, size, "quickWheel.allBrushes");
    assert!(!harness.state().ui.komaphone.quick_wheel.open, "All Brushes must close Quick Wheel");
    assert!(harness.state().ui.brush_picker.is_some(), "All Brushes must open brush_picker");
    harness.key_press(Key::Escape);
    harness.run_steps(2);

    assert_quick_wheel_party_and_advanced(size);
}

fn assert_quick_wheel_party_and_advanced(size: Vec2) {
    // 4g. Also verify Quick Wheel opens cleanly in Party mode.
    let (mut party, _tmp) = build_harness(size, false, true, true, |app| {
        setup_active_corpse_round(app, ["Maya", "Alex", "Sam"]);
    });
    let pc = party.state().last_canvas_rect.center();
    pointer_btn(&mut party, pc, PointerButton::Secondary, true, Modifiers::NONE);
    pointer_btn(&mut party, pc, PointerButton::Secondary, false, Modifiers::NONE);
    party.run_steps(2);
    assert!(party.state().ui.komaphone.quick_wheel.open, "Quick Wheel must open in Party mode");
    assert_eq!(party.state().ui.komaphone.quick_wheel.target, QuickWheelTarget::Document);
    party.key_press(Key::Escape);
    party.run_steps(2);

    // 4h. In Advanced mode (`!app.ui.komaphone.enabled`), plain right-click opens `brush_picker` (NOT Quick Wheel).
    let (mut adv, _tmp) = build_harness(size, false, false, false, |app| {
        open_solo_doc(app, 640, 480, "white");
        app.ui.komaphone.enabled = false;
        app.ui.tool = Tool::Brush;
    });
    let ac = solo_canvas_center(adv.state(), [320.0, 240.0]);
    pointer_btn(&mut adv, ac, PointerButton::Secondary, true, Modifiers::NONE);
    pointer_btn(&mut adv, ac, PointerButton::Secondary, false, Modifiers::NONE);
    adv.run_steps(3);
    assert!(!adv.state().ui.komaphone.quick_wheel.open, "Advanced mode must NOT open Quick Wheel");
    assert!(adv.state().ui.brush_picker.is_some(), "Advanced mode plain right-click must open brush_picker");
}

// ========================================================================= 5. Shared Canvas Wave 3 Parity

#[test]
fn shared_canvas_wave3_parity_and_alt_right_drag_resize() {
    let size = vec2(1280.0, 720.0);
    let tmp_worlds = tempfile::tempdir().expect("worlds tempdir");
    let worlds_path = tmp_worlds.path().join("worlds.sqlite");
    let (mut harness, _tmp) = build_harness(size, false, false, false, move |app| {
        setup_world_canvas(
            app,
            WorldFixture {
                name: "Parity World",
                collapsed: false,
                locked_layer0: false,
                hidden_layers: 0,
                display_name: "Maya",
                with_strokes: true,
                worlds_path: Some(worlds_path),
            },
        );
        app.ui.komaphone.studio_mode = false;
        app.ui.world.tool = WorldTool::Blender;
    });

    // 5a. Simple Mode hides `world.tool.blender` and maps idle Blender -> Brush.
    assert_eq!(harness.state().ui.world.tool, WorldTool::Brush, "Simple Mode must map idle WorldTool::Blender -> Brush");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.tool.blender").is_none(), "Blender tool must be hidden in Simple Mode");
    for id in WORLD_TOOL_IDS_SIMPLE {
        require_rect(&harness.ctx, size, id);
    }
    let draw_brush = require_rect(&harness.ctx, size, "world.drawing");
    assert!((draw_brush.top() - WORLD_HEADER_HEIGHT).abs() <= 0.5, "expected 44pt header with zero stacked toolbar, draw.top={}", draw_brush.top());
    assert!((draw_brush.left() - WORLD_LEFT_RAIL_WIDTH).abs() <= 0.5, "expected 44pt left tool rail, draw.left={}", draw_brush.left());

    // 5b. Studio Mode exposes all 7 tools; Brush -> Blender keeps canvas top constant at 44.0 pt and Blender presets on one floating pill row.
    click_control(&mut harness, size, "komaphone.mode.studio");
    assert!(harness.state().ui.komaphone.studio_mode);
    for id in WORLD_TOOL_IDS_SIMPLE.iter().copied().chain(["world.tool.blender"]) {
        require_rect(&harness.ctx, size, id);
    }
    click_control(&mut harness, size, "world.tool.blender");
    assert_eq!(harness.state().ui.world.tool, WorldTool::Blender);
    let draw_blender = require_rect(&harness.ctx, size, "world.drawing");
    assert!((draw_blender.top() - draw_brush.top()).abs() < 0.01, "World canvas top jumped on Blender: {draw_brush:?} vs {draw_blender:?}");

    let mut preset_top: Option<f32> = None;
    for id in WORLD_BLENDER_PRESET_IDS {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= draw_blender.top() && r.bottom() <= draw_blender.bottom(), "inline preset `{id}` outside floating canvas pill: {r:?}");
        let row_y = *preset_top.get_or_insert(r.top());
        assert!((r.top() - row_y).abs() < 0.5, "inline preset `{id}` wrapped onto a second row: {r:?} vs {row_y}");
    }
    require_rect(&harness.ctx, size, "world.blender.tune");
    for id in WORLD_BLENDER_TUNE_IDS {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none(), "tune control `{id}` must stay inside popover until opened");
    }
    click_control(&mut harness, size, "world.blender.tune");
    for id in WORLD_BLENDER_TUNE_IDS {
        require_rect(&harness.ctx, size, id);
    }
    // Close popover by clicking outside (on header empty space or pressing Escape).
    harness.key_press(Key::Escape);
    harness.run_steps(3);

    // 5c. Plain right-click on Shared Canvas opens Quick Wheel (`QuickWheelTarget::World`); flick to slot 0 (Hard Round) switches back to Brush.
    let wc = draw_blender.center();
    pointer_btn(&mut harness, wc, PointerButton::Secondary, true, Modifiers::NONE);
    pointer_btn(&mut harness, wc, PointerButton::Secondary, false, Modifiers::NONE);
    harness.run_steps(2);
    assert!(harness.state().ui.komaphone.quick_wheel.open, "plain RMB on world must open Quick Wheel");
    assert_eq!(harness.state().ui.komaphone.quick_wheel.target, QuickWheelTarget::World);
    assert_quick_wheel_controls_clamped(&harness.ctx, size);
    harness.key_press(Key::Escape);
    harness.run_steps(2);
    assert!(!harness.state().ui.komaphone.quick_wheel.open);

    // 5d. `Alt+Right-drag` starts `brush_resize` (does NOT open Quick Wheel), updates size/hardness, clears on release & `PointerGone`.
    click_control(&mut harness, size, "world.tool.brush");
    harness.state_mut().session.prefs.edit(|p| p.tools.vary_round_brush_hardness_on_hud = true);
    harness.state_mut().run("tools.setBrush", json!({ "brush": { "size": 24.0, "hardness": 0.4 } })).expect("set brush");
    harness.run_steps(2);

    pointer_btn(&mut harness, wc, PointerButton::Secondary, true, Modifiers::ALT);
    assert!(!harness.state().ui.komaphone.quick_wheel.open, "Alt+Right-drag must NOT open Quick Wheel");
    assert!(!komaphone_studio::can_switch_mode(harness.state()), "world brush_resize must block mode switch");
    harness.event(Event::ModifiersChanged(Modifiers::ALT));
    harness.event(Event::PointerMoved(wc + vec2(20.0, 50.0)));
    harness.step();
    let resized_size = harness.state().session.tools.brush.size;
    let resized_hard = harness.state().session.tools.brush.hardness;
    assert!(resized_size > 50.0, "Alt+Right-drag must increase size, got {resized_size}");
    assert!(resized_hard > 0.55, "Alt+Right-drag downward must increase hardness, got {resized_hard}");
    pointer_btn(&mut harness, wc + vec2(20.0, 50.0), PointerButton::Secondary, false, Modifiers::ALT);
    harness.event(Event::ModifiersChanged(Modifiers::NONE));
    harness.run_steps(3);
    assert!(komaphone_studio::can_switch_mode(harness.state()), "world brush_resize must clear on release");

    // Start again and verify `PointerGone` clears cleanly.
    let size_after_release = harness.state().session.tools.brush.size;
    pointer_btn(&mut harness, wc, PointerButton::Secondary, true, Modifiers::ALT);
    assert!(!komaphone_studio::can_switch_mode(harness.state()));
    harness.event(Event::PointerGone);
    harness.event(Event::ModifiersChanged(Modifiers::NONE));
    harness.run_steps(3);
    assert!(komaphone_studio::can_switch_mode(harness.state()), "world brush_resize must clear on PointerGone");
    harness.event(Event::PointerMoved(wc + vec2(80.0, 0.0)));
    harness.step();
    assert!((harness.state().session.tools.brush.size - size_after_release).abs() < 1e-4, "motion after PointerGone must not resize brush");

    // 5e. `Alt+Left-click` eyedropper still works without starting a stroke or Quick Wheel.
    harness.state_mut().run("tools.setColors", json!({ "foreground": [0.0, 0.0, 0.0, 1.0] })).expect("set black fg");
    harness.run_steps(2);
    // Click near the bottom-left white paper margin of the world canvas so it samples white (distinct from black).
    let sample_pos = pos2(draw_blender.left() + 40.0, draw_blender.bottom() - 40.0);
    pointer_btn(&mut harness, sample_pos, PointerButton::Primary, true, Modifiers::ALT);
    pointer_btn(&mut harness, sample_pos, PointerButton::Primary, false, Modifiers::ALT);
    harness.event(Event::ModifiersChanged(Modifiers::NONE));
    harness.run_steps(3);
    assert!(!harness.state().ui.komaphone.quick_wheel.open);
    let fg = harness.state().session.tools.foreground;
    assert!(fg[0] > 0.9 && fg[1] > 0.9 && fg[2] > 0.9, "Alt+Left-click eyedropper must sample visible paper/pixel, got {fg:?}");
    assert!(komaphone_studio::can_switch_mode(harness.state()), "Alt+Left-click eyedropper must not leave an unfinished stroke");
}

// ========================================================================= Visual QA Offscreen Screenshot Capture

fn render_wave3_screenshot(
    out_dir: &Path,
    filename: &str,
    size: Vec2,
    with_local_projects: bool,
    with_rooms: bool,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
    after_init: impl FnOnce(&mut Wave3Harness),
) {
    let (mut harness, _tmp) = build_harness(size, true, with_local_projects, with_rooms, configure);
    after_init(&mut harness);
    harness.run_steps(8);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!(img.width(), size.x as u32);
    assert_eq!(img.height(), size.y as u32);
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn wave3_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_WAVE3_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

    // 1 & 2: Solo Drawing Simple Mode at 1280x720 and 1600x900.
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_wave3_screenshot(
            &out_dir,
            &format!("solo-simple-{tag}.png"),
            size,
            false,
            false,
            |app| {
                setup_solo_with_fx_layers(app);
                paint_solo_sample_art(app);
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
                app.run("tools.setColors", json!({ "foreground": [0.22, 0.56, 0.84, 1.0], "background": [0.95, 0.86, 0.62, 1.0] })).expect("colors");
                app.run("tools.setBrush", json!({ "brush": { "size": 28.0, "opacity": 0.85 } })).expect("brush");
            },
            |_| {},
        );
    }

    // 3: Party Drawing (Exquisite Corpse Rd 2) in Simple Mode at 1280x720.
    render_wave3_screenshot(
        &out_dir,
        "party-simple-1280x720.png",
        vec2(1280.0, 720.0),
        true,
        true,
        |app| {
            setup_active_corpse_round(app, ["Maya", "Alex", "Sam"]);
            for stroke in [
                json!({"points": [[445, 0], [445, 80], [375, 110], [375, 410]], "size": 10, "color": [0.20, 0.24, 0.34, 1.0], "seed": 31}),
                json!({"points": [[579, 0], [579, 80], [649, 110], [649, 410]], "size": 10, "color": [0.20, 0.24, 0.34, 1.0], "seed": 32}),
                json!({"points": [[375, 110], [649, 110]], "size": 10, "color": [0.76, 0.58, 0.30, 1.0], "seed": 33}),
                json!({"points": [[460, 220], [512, 170], [564, 220], [512, 270], [460, 220]], "size": 12, "color": [0.22, 0.66, 0.56, 1.0], "seed": 34}),
            ] {
                let _ = app.session.execute("paint.stroke", stroke);
            }
            let _ = app.session.flush_local_projects(Duration::from_secs(20));
            app.run("tools.setBrush", json!({ "brush": { "size": 16.0, "opacity": 0.90 } })).expect("brush");
        },
        |_| {},
    );

    // 4 & 5: Solo Drawing Studio Mode at 1280x720 and 1600x900.
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_wave3_screenshot(
            &out_dir,
            &format!("solo-studio-{tag}.png"),
            size,
            false,
            false,
            |app| {
                setup_solo_with_fx_layers(app);
                paint_solo_sample_art(app);
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
                app.ui.komaphone.studio_mode = true;
                app.ui.color_panel.mode = ColorPanelMode::ColorWheel;
                app.run("tools.setColors", json!({ "foreground": [0.22, 0.56, 0.84, 1.0], "background": [0.95, 0.78, 0.34, 1.0] })).expect("colors");
                app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 24.0, "opacity": 0.90, "hardness": 0.85 } })).expect("brush");
            },
            |_| {},
        );
    }

    // 6: Studio Mode with Blender active (inline 5-pill strip in same 38 px row) at 1280x720.
    render_wave3_screenshot(
        &out_dir,
        "solo-studio-blender-1280x720.png",
        vec2(1280.0, 720.0),
        false,
        false,
        |app| {
            setup_solo_with_fx_layers(app);
            paint_solo_sample_art(app);
            set_signed_in_profile(app, make_participant(0, "Maya"), true);
            app.ui.komaphone.studio_mode = true;
            app.run("tools.setBrush", json!({ "preset": "Blender Basic" })).expect("Blender Basic");
        },
        |_| {},
    );

    // 7 & 8: Krita Quick Wheel open over Solo Studio canvas (6 populated recent colors) at 1280x720 and 1600x900.
    let recents = [[0.22, 0.56, 0.84], [0.88, 0.36, 0.26], [0.24, 0.68, 0.48], [0.95, 0.76, 0.30], [0.58, 0.38, 0.78], [0.18, 0.20, 0.26]];
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_wave3_screenshot(
            &out_dir,
            &format!("quick-wheel-solo-{tag}.png"),
            size,
            false,
            false,
            move |app| {
                setup_solo_with_fx_layers(app);
                paint_solo_sample_art(app);
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
                app.ui.komaphone.studio_mode = true;
                app.run("tools.setColors", json!({ "foreground": [0.22, 0.56, 0.84, 1.0] })).expect("fg");
                app.run("tools.setBrush", json!({ "preset": "Ink Pen", "brush": { "size": 14.0, "opacity": 0.92 } })).expect("brush");
                for &rgb in recents.iter().rev() {
                    komaphone_quick_wheel::record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
                }
            },
            |harness| {
                let c = harness.state().last_canvas_rect.center() + vec2(0.0, -40.0);
                pointer_btn(harness, c, PointerButton::Secondary, true, Modifiers::NONE);
                pointer_btn(harness, c, PointerButton::Secondary, false, Modifiers::NONE);
            },
        );
    }

    // 9: Shared Canvas Studio Mode with `[Simple | Studio]` in header, constant 62 px inline Blender row, and `Alt+Right-drag` live resize circle + matte HUD at 1280x720.
    {
        let tmp_worlds = tempfile::tempdir().expect("worlds tempdir");
        let worlds_path = tmp_worlds.path().join("worlds.sqlite");
        render_wave3_screenshot(
            &out_dir,
            "world-alt-resize-1280x720.png",
            vec2(1280.0, 720.0),
            false,
            false,
            move |app| {
                setup_world_canvas(
                    app,
                    WorldFixture {
                        name: "Weekend Jam",
                        collapsed: false,
                        locked_layer0: false,
                        hidden_layers: 0,
                        display_name: "Maya",
                        with_strokes: true,
                        worlds_path: Some(worlds_path),
                    },
                );
                app.ui.komaphone.studio_mode = true;
                app.ui.world.tool = WorldTool::Blender;
                app.session.prefs.edit(|p| p.tools.vary_round_brush_hardness_on_hud = true);
                app.run("tools.setBrush", json!({ "preset": "Blender Basic", "brush": { "size": 48.0, "hardness": 0.35 } })).expect("blender");
            },
            |harness| {
                for _ in 0..40 {
                    harness.run_steps(2);
                    std::thread::sleep(Duration::from_millis(8));
                }
                harness.state_mut().session.worlds.error = None;
                harness.run_steps(2);
                let size = vec2(1280.0, 720.0);
                let anchor = require_rect(&harness.ctx, size, "world.drawing").center() + vec2(-60.0, -20.0);
                pointer_btn(harness, anchor, PointerButton::Secondary, true, Modifiers::ALT);
                harness.event(Event::ModifiersChanged(Modifiers::ALT));
                harness.event(Event::PointerMoved(anchor + vec2(24.0, 45.0)));
                harness.step();
            },
        );
    }
}
