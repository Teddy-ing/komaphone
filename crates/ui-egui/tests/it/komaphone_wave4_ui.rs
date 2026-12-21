//! Wave 4 headless UI integration regression tests covering Shared Canvas Option B spatial chrome
//! (`44 px` top header, `44 px` 8-tool left rail incl. `WorldTool::Line`, Simple bottom-left pill,
//! Studio top-center single-row pill w/ inline 5-pill Blender strip & `Tune`, `WorldTool::Line`
//! coexistence, bottom-right spatial HUD, collapsed right-dock reopen handle, open-canvas area
//! gain, floating-pill hit-layer / `world_probe.obscured` occlusion, and `forget_controls` cleanup),
//! the hideable `244 px` right dock (`[ Layers | Colors | World ]`, `f32` `color_field_fill_id`,
//! `24x24 pt` layer targets, `UI-17` zero-shift `"N hidden — Show all"` chip, disconnected/empty
//! states, and contextual Review/Tour/Flight transport pill when dock is hidden), Canvas Gallery &
//! Share/Members modals (`> 4` peers, `[Locate]` excluding self, `HIC-09` `accept_code` redaction,
//! `Escape` dismiss), Gallery `160x160` thumbnail grid (`4` `G1` sections, responsive columns,
//! `Import & Backups` modal w/ quota, grouped 3-row inspector, and inline `Place in Shared Canvas`
//! / `Place still` target-canvas picker), plus opt-in offscreen wgpu PNG screenshot capture.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Event, Id, Key, Modifiers, PointerButton, Pos2, Rect, Shape, TextureId, Vec2, ViewportCommand, ViewportId, pos2, vec2};
use photocraft_engine::Session;
use photocraft_engine::canvases::Flight;
use photocraft_engine::gallery::GalleryItem;
use photocraft_engine::gallery_media::{ReplayInfo, ReplayMoment};
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::gallery::GalleryManifest;
use photocraft_engine::party::room::{Assignment, MemberView, Phase, RevealedEntry, RoomView};
use photocraft_engine::party::{
    AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, DeviceId, GameId, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef, RoomId,
};
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{
        AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, ReviewState, Tour, TourId, TourStop, WorldOp, WorldState, review::Interval, tours::TourPlayback,
    },
    world_protocol::{CanvasSummary, Member, Peer, Person, TrashedCanvas},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::control::{self, ControlRequest};
use photocraft_ui_egui::komaphone_account::PostSignInTarget;
use photocraft_ui_egui::komaphone_gallery::{CompletedFilter, GallerySection};
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::theme::ThemeKind;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Wave4Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://komaphone.tedsoftware.org";
const WINDOWS_CAPTION_WIDTH: f32 = 138.0;

// Option B geometry constants.
const WORLD_HEADER_HEIGHT: f32 = 44.0;
const WORLD_LEFT_RAIL_WIDTH: f32 = 44.0;
const WORLD_RIGHT_DOCK_WIDTH: f32 = 270.0;

// Pre-Wave-4 geometry constants (HEAD: 42 px header + 62 px toolbar + 50 px bottom status,
// 260 px expanded left sidebar / 32 px collapsed left sidebar).
const OLD_VERTICAL_CHROME: f32 = 42.0 + 62.0 + 50.0;
const OLD_SIDEBAR_EXPANDED: f32 = 260.0;
const OLD_SIDEBAR_COLLAPSED: f32 = 32.0;

const WORLD_HEADER_IDS: &[&str] = &["world.home", "world.canvasMenu", "world.syncPill", "world.revision", "world.share", "account.pill"];

const WORLD_TOOLS: &[&str] = &[
    "world.tool.brush",
    "world.tool.pencil",
    "world.tool.eraser",
    "world.tool.fill",
    "world.tool.line",
    "world.tool.rectangle",
    "world.tool.triangle",
    "world.tool.ellipse",
    "world.tool.eyedropper",
    "world.tool.pan",
];

const WORLD_RAIL_EXTRAS: &[&str] = &["world.color", "world.color.bg", "world.color.swap", "komaphone.world.undo", "komaphone.world.redo"];

const WORLD_LINE_STYLE_IDS: &[&str] =
    &["world.line.style.solid", "world.line.style.dashed", "world.line.style.dotted", "world.line.cap.round", "world.line.cap.flat", "world.line.cap.square"];

const WORLD_LINE_ARROW_IDS: &[&str] =
    &["world.line.arrowStart", "world.line.arrowEnd", "world.line.arrowWidth", "world.line.arrowLength", "world.line.arrowConcavity"];

const GALLERY_CARD_W: f32 = 172.0;
const GALLERY_CARD_H: f32 = 223.0;
const GALLERY_CARD_GAP: f32 = 10.0;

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

fn hex64(n: u128) -> String {
    format!("{n:064x}")
}

fn viewport_rect(size: Vec2) -> Rect {
    Rect::from_min_size(Pos2::ZERO, size)
}

fn build_harness(size: Vec2, wgpu: bool, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> Wave4Harness {
    let mut builder = egui_kittest::Harness::builder().with_size(size).with_pixels_per_point(1.0).with_step_dt(1.0 / 60.0).with_max_steps(64);
    if wgpu {
        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        builder = builder.with_render_options(render_options).wgpu();
    }
    let mut harness = builder.build_eframe(move |cc| {
        let services = Services { check_updates: Some(offline_update_stub()), ..Services::default() };
        let session = Session::new();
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
    harness
}

fn pointer_btn(harness: &mut Wave4Harness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut Wave4Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn click_control(harness: &mut Wave4Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.run_steps(4);
}

fn require_rect(ctx: &egui::Context, size: Vec2, id: &str) -> Rect {
    let rect = komaphone_workspace::control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    assert!(viewport_rect(size).expand(0.5).contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    assert!(rect.width() > 4.0 && rect.height() > 4.0, "control `{id}` collapsed at {size:?}: {rect:?}");
    rect
}

fn assert_left_to_right(ctx: &egui::Context, size: Vec2, ids: &[&str], min_gap: f32) {
    let rects: Vec<(&str, Rect)> = ids.iter().map(|&id| (id, require_rect(ctx, size, id))).collect();
    for pair in rects.windows(2) {
        let (a_id, a) = pair[0];
        let (b_id, b) = pair[1];
        assert!(a.right() + min_gap <= b.left() + 0.1, "horizontal order/overlap error at {size:?}: `{a_id}` ({a:?}) vs `{b_id}` ({b:?})");
    }
}

fn assert_same_row(ctx: &egui::Context, size: Vec2, ids: &[&str], max_center_delta: f32) {
    let rects: Vec<(&str, Rect)> = ids.iter().map(|&id| (id, require_rect(ctx, size, id))).collect();
    let base_y = rects[0].1.center().y;
    for (id, r) in &rects[1..] {
        assert!((r.center().y - base_y).abs() <= max_center_delta, "control `{id}` wrapped/misaligned at {size:?}: {r:?} vs base center_y={base_y}");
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

fn collect_text_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
    fn visit(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
        match shape {
            Shape::Text(text) => {
                let r = text.visual_bounding_rect().intersect(clip);
                if r.is_positive() {
                    out.push((text.galley.text().to_owned(), r));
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

fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    collect_text_rects(shapes).into_iter().map(|(t, _)| t).collect()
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

fn make_participant(index: u8, name: &str) -> Participant {
    Participant {
        id: ParticipantId::new(&hex32(u128::from(index) + 1)).expect("participant id"),
        device: DeviceId::new(&hex32(u128::from(index) + 11)).expect("device id"),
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

fn make_world_stroke(canvas: CanvasId, id: u128, owner: OwnerId, layer: u8, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]) -> Stroke {
    let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").expect("Hard Round").brush;
    brush.size = size;
    brush.hardness = 0.90;
    brush.opacity = color[3];
    brush.color = color;
    brush.seed = 1200 + id as u64;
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

fn make_sample_world(
    cid: CanvasId,
    owner: OwnerId,
    dev: WorldDeviceId,
    name: &str,
    palette_variant: u8,
    lock_layer0: bool,
) -> (CanvasSummary, Arc<WorldState>) {
    let mut world = WorldState::new(cid, owner, name.into()).expect("world state");
    let mut op = 1u128 + u128::from(palette_variant) * 100;
    let layer_names = [
        ("Background Wash", 0.95_f32, lock_layer0),
        ("Sky & Clouds", 0.85, false),
        ("Midground Hills", 1.0, false),
        ("Architecture", 1.0, false),
        ("Characters", 1.0, false),
        ("Ink Lineart", 1.0, false),
        ("Highlights", 0.65, false),
        ("Sketch Notes", 0.50, false),
    ];
    for (idx, (lname, opacity, locked)) in layer_names.into_iter().enumerate() {
        let exp = world.layers_revision;
        apply_world_op(
            &mut world,
            op,
            owner,
            dev,
            Edit::UpdateLayer {
                layer: idx as u8,
                name: lname.into(),
                opacity,
                locked,
                blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: exp,
            },
        );
        op += 1;
    }
    type SampleStrokeSpec = (u8, Vec<[f64; 2]>, f32, [f32; 4]);
    let strokes: Vec<SampleStrokeSpec> = match palette_variant % 3 {
        0 => vec![
            (1, vec![[-340.0, -70.0], [340.0, -70.0]], 220.0, [0.46, 0.72, 0.94, 1.0]),
            (2, vec![[-340.0, 75.0], [-80.0, 20.0], [140.0, 55.0], [340.0, 30.0]], 140.0, [0.22, 0.62, 0.44, 1.0]),
            (3, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0]], 44.0, [0.86, 0.36, 0.24, 1.0]),
            (4, vec![[-140.0, -15.0], [140.0, -15.0]], 22.0, [0.95, 0.78, 0.28, 1.0]),
            (5, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0], [-180.0, 55.0]], 7.0, [0.14, 0.17, 0.24, 1.0]),
            (6, vec![[190.0, -110.0], [192.0, -110.0]], 68.0, [0.98, 0.88, 0.44, 1.0]),
        ],
        1 => vec![
            (1, vec![[-320.0, -40.0], [320.0, -40.0]], 240.0, [0.94, 0.62, 0.42, 1.0]),
            (2, vec![[-320.0, 80.0], [320.0, 80.0]], 160.0, [0.28, 0.30, 0.56, 1.0]),
            (4, vec![[-120.0, 20.0], [0.0, -80.0], [120.0, 20.0], [0.0, 90.0], [-120.0, 20.0]], 34.0, [0.96, 0.86, 0.52, 1.0]),
            (5, vec![[-220.0, 110.0], [220.0, 110.0]], 14.0, [0.16, 0.14, 0.28, 1.0]),
        ],
        _ => vec![
            (1, vec![[-320.0, 0.0], [320.0, 0.0]], 260.0, [0.18, 0.52, 0.58, 1.0]),
            (3, vec![[-190.0, -70.0], [0.0, 85.0], [190.0, -70.0]], 48.0, [0.90, 0.44, 0.58, 1.0]),
            (5, vec![[-90.0, -20.0], [90.0, 40.0]], 18.0, [0.96, 0.92, 0.72, 1.0]),
        ],
    };
    for (layer, pts, size, color) in strokes {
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
        updated_ms: 1_795_200_000_000 + u64::from(palette_variant) * 60_000,
        import_origin: None,
    };
    (summary, Arc::new(world))
}

struct WorldSetup<'a> {
    name: &'a str,
    studio_mode: bool,
    collapsed: bool,
    locked_layer0: bool,
    active_layer: u8,
    hidden_layers: u8,
    remote_peers: u8,
    include_self_peer: bool,
    display_name: &'a str,
    worlds_path: Option<PathBuf>,
}

impl Default for WorldSetup<'_> {
    fn default() -> Self {
        Self {
            name: "Weekend Mural",
            studio_mode: false,
            collapsed: false,
            locked_layer0: false,
            active_layer: 5,
            hidden_layers: 0,
            remote_peers: 0,
            include_self_peer: false,
            display_name: "Maya",
            worlds_path: None,
        }
    }
}

struct WorldIds {
    owner: OwnerId,
    canvas: CanvasId,
    peer_profiles: Vec<OwnerId>,
}

fn setup_world(app: &mut PhotocraftApp, cfg: WorldSetup<'_>) -> WorldIds {
    let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2000)).expect("device");
    let cid = CanvasId::new(&hex32(0xA001)).expect("canvas");
    let (summary, world_arc) = make_sample_world(cid, owner, dev, cfg.name, 0, cfg.locked_layer0);
    if let Some(path) = cfg.worlds_path {
        app.session.enable_worlds(path, Default::default()).expect("enable worlds");
        app.session.world_open(cid).expect("world open");
    }
    let mut people = vec![Person { profile: owner, display_name: cfg.display_name.into() }];
    let mut members = vec![Member { profile: owner, owner: true }];
    let mut peers = Vec::new();
    let mut peer_profiles = Vec::new();
    let home = coordinates::home(cid);
    if cfg.include_self_peer {
        peers.push(Peer {
            profile: owner,
            device: dev,
            camera: home.clone(),
            preview: vec![],
            cursor: None,
            stroke: None,
            expires_at_ms: u64::MAX,
            active_layer: 0,
        });
    }
    let peer_names = ["Alex", "Sam", "Priya", "Jordan", "Nora", "Devon", "Tessa", "Liam"];
    for idx in 0..cfg.remote_peers {
        let profile = OwnerId::new(&hex32(0x1100 + u128::from(idx))).expect("peer profile");
        let pdev = WorldDeviceId::new(&hex32(0x2100 + u128::from(idx))).expect("peer device");
        let pname = peer_names.get(usize::from(idx)).copied().unwrap_or("Artist");
        people.push(Person { profile, display_name: pname.into() });
        members.push(Member { profile, owner: false });
        let offset = coordinates::point(&RegionKey::default(), [300.0 * f64::from(idx + 1), -120.0 * f64::from(idx)]).expect("pt");
        let pcam = coordinates::target(cid, offset, 0, 1.0).expect("cam");
        peers.push(Peer { profile, device: pdev, camera: pcam, preview: vec![], cursor: None, stroke: None, expires_at_ms: u64::MAX, active_layer: 0 });
        peer_profiles.push(profile);
    }
    people.sort_by_key(|p| p.profile);
    app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = people;
    app.session.worlds.members = members;
    app.session.worlds.peers = peers;
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer { camera: home, bookmarks: vec![], review: None, active_layer: cfg.active_layer, hidden_layers: cfg.hidden_layers },
        notice: None,
    });
    set_signed_in_profile(app, make_participant(0, cfg.display_name), true);
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = cfg.studio_mode;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = cfg.collapsed;
    WorldIds { owner, canvas: cid, peer_profiles }
}

fn settle_world_visual(harness: &mut Wave4Harness) {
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
    harness.state_mut().session.worlds.error = None;
    harness.state_mut().ui.world.message = None;
    harness.run_steps(4);
}

fn assert_world_rail_fits(ctx: &egui::Context, size: Vec2, tool_ids: &[&str]) {
    let mut all: Vec<&str> = tool_ids.to_vec();
    all.extend_from_slice(WORLD_RAIL_EXTRAS);
    for &id in &all {
        let r = require_rect(ctx, size, id);
        assert!(r.left() >= 0.0 && r.right() <= WORLD_LEFT_RAIL_WIDTH + 0.5, "rail `{id}` outside 44px rail at {size:?}: {r:?}");
        assert!(r.top() >= WORLD_HEADER_HEIGHT - 0.5 && r.bottom() <= size.y + 0.5, "rail `{id}` clipped vertically at {size:?}: {r:?}");
    }
    assert_no_pairwise_overlap(ctx, size, &all, &[("world.color", "world.color.bg")]);
    // Tools should stack strictly top-to-bottom.
    for pair in tool_ids.windows(2) {
        let a = require_rect(ctx, size, pair[0]);
        let b = require_rect(ctx, size, pair[1]);
        assert!(a.bottom() <= b.top() + 0.1, "rail tools `{}` ({a:?}) and `{}` ({b:?}) overlap vertically", pair[0], pair[1]);
    }
}

fn make_procedural_image(w: u32, h: u32, variant: u32) -> Arc<RoomImage> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let palettes = [
        ([244, 212, 168], [62, 118, 178], [218, 92, 68]),
        ([188, 224, 214], [46, 84, 112], [238, 176, 72]),
        ([232, 204, 228], [94, 58, 128], [64, 168, 142]),
        ([214, 228, 196], [56, 116, 74], [212, 108, 118]),
        ([206, 218, 240], [42, 62, 104], [240, 146, 74]),
        ([242, 226, 198], [134, 74, 54], [74, 146, 186]),
    ];
    let (bg, mid, accent) = palettes[(variant as usize) % palettes.len()];
    let cx = w as f32 * (0.35 + 0.08 * ((variant % 4) as f32));
    let cy = h as f32 * (0.38 + 0.07 * (((variant / 2) % 3) as f32));
    let rad = (w.min(h) as f32) * (0.22 + 0.03 * ((variant % 3) as f32));
    for y in 0..h {
        let fy = y as f32 / h.max(1) as f32;
        for x in 0..w {
            let fx = x as f32 / w.max(1) as f32;
            let mut c = [(bg[0] as f32 * (1.0 - fy * 0.25)) as u8, (bg[1] as f32 * (1.0 - fy * 0.20)) as u8, (bg[2] as f32 * (1.0 - fy * 0.12)) as u8];
            let hill = 0.62 + 0.08 * ((fx * std::f32::consts::TAU + variant as f32).sin());
            if fy > hill {
                c = mid;
            }
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            if dx * dx + dy * dy <= rad * rad {
                c = accent;
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn make_gallery_item(seed: u64, title: &str, kind: &str, draft: bool, trashed: bool) -> GalleryItem {
    let id = ProjectId::new(&hex32(u128::from(seed))).expect("project id");
    GalleryItem {
        id,
        title: title.into(),
        kind: kind.into(),
        authors: vec!["Maya".into(), "Alex".into()],
        updated_at: format!("2026-12-{:02}T14:30:00Z", 1 + (seed % 15)),
        favorite: false,
        trashed,
        complete: true,
        draft,
        revision: 1,
        state: if draft { "Temporary draft" } else { "Saved drawing" }.into(),
        source_projects: vec![id],
        saved_matches_head: false,
        has_saved_copy: false,
        has_unsaved_edits: false,
        untouched_blank: false,
        covered_by_game: false,
    }
}

fn make_game_manifest(project_seed: u64, title: &str, mode: Mode) -> (GalleryManifest, RoomId, GameId) {
    let pid = ProjectId::new(&hex32(u128::from(project_seed))).expect("pid");
    let game = GameId::new(&hex32(0x7700 + u128::from(project_seed))).expect("game");
    let room_id = RoomId::new(&hex32(0x8800 + u128::from(project_seed))).expect("room");
    let a1 = make_participant(0, "Maya");
    let a2 = make_participant(1, "Alex");
    let asset = |n: u128| AssetRef { hash: AssetHash::new(&hex64(n)).expect("hash"), bytes: 256 };
    let mut reveal = Vec::new();
    for chain in 0..2u8 {
        for round in 0..2u8 {
            let assignment = Assignment {
                id: AssignmentId { game, chain, round },
                player: if (chain + round) % 2 == 0 { a1.id } else { a2.id },
                project: ProjectId::new(&hex32(0x9000 + u128::from(chain) * 2 + u128::from(round))).expect("p"),
            };
            let checkpoint = CheckpointRef { id: CheckpointId::new(assignment.project.as_str()).expect("cp"), asset: asset(2) };
            reveal.push(RevealedEntry::Artwork {
                assignment,
                revision: 1,
                image: asset(1),
                checkpoint,
                replay: Box::new(ReplayRef {
                    id: ReplayId::new(&hex32(0x9500)).expect("rp"),
                    manifest: None,
                    baseline: checkpoint,
                    end_event: None,
                    event_count: 0,
                    duration_ms: 0,
                }),
                assets: vec![asset(1), asset(2)],
                extent: None,
            });
        }
    }
    let room = RoomView {
        id: room_id,
        revision: 8,
        epoch: 1,
        phase: Phase::Reveal,
        round: 1,
        mode,
        timer_ms: None,
        moderator: a1.id,
        members: vec![MemberView { participant: a1.clone(), connected: true, ready: true }, MemberView { participant: a2, connected: true, ready: true }],
        waiting: vec![],
        paused: None,
        deadline_ms: None,
        assignment: None,
        reveal,
    };
    let mut manifest = GalleryManifest::from_reveal(pid, &room, a1.id, "2026-12-15T18:00:00Z".into()).expect("manifest");
    manifest.title = title.into();
    (manifest, room_id, game)
}

fn make_project_manifest(project_seed: u64, title: &str) -> GalleryManifest {
    let pid = ProjectId::new(&hex32(u128::from(project_seed))).expect("pid");
    let asset = AssetRef { hash: AssetHash::new(&hex64(project_seed as u128)).expect("hash"), bytes: 256 };
    GalleryManifest {
        schema_version: photocraft_engine::party::gallery::GALLERY_SCHEMA,
        id: pid,
        title: title.into(),
        created_at: "2026-12-12T10:00:00Z".into(),
        updated_at: "2026-12-15T14:30:00Z".into(),
        authors: vec![make_participant(0, "Maya")],
        content: photocraft_engine::party::gallery::GalleryContent::Project { checkpoint: asset, direct_assets: vec![], replay: None },
        provenance: None,
        notes: vec![],
        fps: 6,
        looping: true,
    }
}

fn send_control(
    harness: &mut Wave4Harness,
    method: &str,
    params: serde_json::Value,
) -> (control::Outcome, std::sync::mpsc::Receiver<control::ControlResponse>) {
    let (req, rx) = ControlRequest::new(method, params);
    let ctx = harness.ctx.clone();
    let outcome = control::handle(harness.state_mut(), &ctx, &req);
    (outcome, rx)
}

fn output_has_screenshot_cmd(harness: &Wave4Harness) -> bool {
    harness.output().viewport_output.get(&ViewportId::ROOT).is_some_and(|vo| vo.commands.iter().any(|cmd| matches!(cmd, ViewportCommand::Screenshot(_))))
}

// ========================================================================= 1. Option B Chrome, Line Coexistence, Area & Occlusion

fn assert_option_b_chrome_at_size(size: Vec2) {
    let caption_left = size.x - WINDOWS_CAPTION_WIDTH;
    let (mut harness, _worlds_tmp) = {
        let tmp = tempfile::tempdir().expect("worlds tempdir");
        let path = tmp.path().join("worlds.sqlite");
        let h = build_harness(size, false, move |app| {
            setup_world(
                app,
                WorldSetup {
                    name: "Very Long Collaborative Canvas Name",
                    studio_mode: false,
                    collapsed: false,
                    hidden_layers: 0b0000_0010,
                    display_name: "BartholomewLong",
                    worlds_path: Some(path),
                    ..Default::default()
                },
            );
            app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 24.0, "opacity": 0.9, "hardness": 0.85 } })).expect("brush");
        });
        (h, tmp)
    };
    harness.state_mut().session.worlds.error = None;
    harness.state_mut().ui.world.message = None;
    harness.run_steps(2);

    // 44 px top bar with caption clearance.
    for &id in WORLD_HEADER_IDS {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= 0.0 && r.bottom() <= WORLD_HEADER_HEIGHT + 0.5, "header `{id}` outside 44px bar at {size:?}: {r:?}");
        assert!(r.right() <= caption_left + 0.1, "header `{id}` hit captions at {size:?}: {r:?}");
    }
    assert_eq!(require_rect(&harness.ctx, size, "world.activeName"), require_rect(&harness.ctx, size, "world.canvasMenu"));
    assert_left_to_right(&harness.ctx, size, WORLD_HEADER_IDS, 0.0);

    // Studio-only: 7 visible tools (incl. world.tool.line; Blender hidden/forgotten), right dock open by default.
    assert!(harness.state().ui.komaphone.studio_mode);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.tool.blender").is_none(), "Blender must be hidden");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.mode.toggle").is_none(), "mode toggle must be hidden");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.dock.tab.draw").is_some(), "right dock defaults open");
    assert_world_rail_fits(&harness.ctx, size, WORLD_TOOLS);

    let old_expanded_area = (size.x - OLD_SIDEBAR_EXPANDED) * (size.y - OLD_VERTICAL_CHROME);
    let old_collapsed_area = (size.x - OLD_SIDEBAR_COLLAPSED) * (size.y - OLD_VERTICAL_CHROME);

    // Collapsing the dock reveals full canvas, bottom-right spatial HUD layer badge, and reopen handle.
    click_control(&mut harness, size, "world.sidebar.toggle");
    let draw_collapsed = require_rect(&harness.ctx, size, "world.drawing");
    assert!((draw_collapsed.left() - WORLD_LEFT_RAIL_WIDTH).abs() <= 0.5, "draw_collapsed.left={}", draw_collapsed.left());
    assert!((draw_collapsed.top() - WORLD_HEADER_HEIGHT).abs() <= 0.5, "draw_collapsed.top={}", draw_collapsed.top());
    assert!((draw_collapsed.right() - size.x).abs() <= 0.5, "draw_collapsed.right={}", draw_collapsed.right());
    let collapsed_area = draw_collapsed.width() * draw_collapsed.height();
    assert!(
        collapsed_area > old_collapsed_area * 1.12,
        "Collapsed area must reclaim >12% vs old collapsed at {size:?}: {collapsed_area} vs {old_collapsed_area}"
    );
    assert!(collapsed_area > old_expanded_area * 1.30, "Collapsed area must reclaim >30% vs old expanded at {size:?}: {collapsed_area} vs {old_expanded_area}");

    let spatial_ids = ["world.hud.layer", "world.hud.bookmarks", "komaphone.world.home", "world.zoom"];
    for &id in &spatial_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() > size.y * 0.75 && r.right() <= size.x, "spatial `{id}` should be bottom-right: {r:?}");
    }
    assert_eq!(require_rect(&harness.ctx, size, "world.activeLayerBadge"), require_rect(&harness.ctx, size, "world.hud.layer"));
    assert_eq!(require_rect(&harness.ctx, size, "world.dimensions"), require_rect(&harness.ctx, size, "world.zoom"));
    assert_same_row(&harness.ctx, size, &spatial_ids, 2.0);
    assert_left_to_right(&harness.ctx, size, &spatial_ids, 0.0);
    let reopen = require_rect(&harness.ctx, size, "world.sidebar.toggle");
    assert!(reopen.right() >= size.x - 16.0 && reopen.top() >= WORLD_HEADER_HEIGHT + 40.0, "reopen handle mispositioned at {size:?}: {reopen:?}");

    // Re-open right dock and inspect Line & Brush top-center pills.
    click_control(&mut harness, size, "world.sidebar.toggle");
    click_control(&mut harness, size, "world.tool.line");
    assert_eq!(harness.state().ui.world.tool, WorldTool::Line);
    assert_studio_option_b_at_size(&mut harness, size, old_expanded_area, old_collapsed_area);
}

fn assert_studio_option_b_at_size(harness: &mut Wave4Harness, size: Vec2, old_expanded_area: f32, old_collapsed_area: f32) {
    assert!(harness.state().ui.komaphone.studio_mode);
    assert_world_rail_fits(&harness.ctx, size, WORLD_TOOLS);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.hud.layer").is_none(), "HUD layer button hides while right dock is open");

    let draw_studio_open = require_rect(&harness.ctx, size, "world.drawing");
    assert!((draw_studio_open.left() - WORLD_LEFT_RAIL_WIDTH).abs() <= 0.5);
    assert!((draw_studio_open.top() - WORLD_HEADER_HEIGHT).abs() <= 0.5);
    assert!((draw_studio_open.right() - (size.x - WORLD_RIGHT_DOCK_WIDTH)).abs() <= 1.0, "draw_studio_open.right={}", draw_studio_open.right());
    let studio_open_area = draw_studio_open.width() * draw_studio_open.height();
    assert!(
        studio_open_area > old_expanded_area * 1.10,
        "Studio open area must reclaim >10% vs old expanded at {size:?}: {studio_open_area} vs {old_expanded_area}"
    );

    // Studio Line options pill in top-center, single row, no overlap with rail or dock.
    let studio_line_ids = ["world.width", "world.opacity", "world.line.style", "world.line.arrows", "world.brush.lockWidth"];
    for &id in &studio_line_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= draw_studio_open.left() && r.right() <= draw_studio_open.right(), "Studio Line `{id}` outside canvas at {size:?}: {r:?}");
        assert!(r.top() >= WORLD_HEADER_HEIGHT && r.top() < WORLD_HEADER_HEIGHT + 36.0, "Studio Line `{id}` not top-center: {r:?}");
    }
    assert_same_row(&harness.ctx, size, &studio_line_ids, 2.0);
    assert_left_to_right(&harness.ctx, size, &studio_line_ids, 0.0);
    click_control(harness, size, "world.line.style");
    for &id in WORLD_LINE_STYLE_IDS {
        require_rect(&harness.ctx, size, id);
    }
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    click_control(harness, size, "world.line.arrows");
    for &id in WORLD_LINE_ARROW_IDS {
        require_rect(&harness.ctx, size, id);
    }
    harness.key_press(Key::Escape);
    harness.run_steps(3);

    // Studio Brush pill (with `Size: Screen` / `Brush Settings (F5)` fitting cleanly on one row).
    click_control(harness, size, "world.tool.brush");
    for &id in ["world.line.style", "world.line.arrows"].iter().chain(WORLD_LINE_STYLE_IDS.iter()) {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none(), "stale Line control `{id}` after switching to Brush");
    }
    let studio_brush_ids = [
        "world.brush.preset",
        "world.brush.mode",
        "world.width",
        "world.opacity",
        "world.flow",
        "world.hardness",
        "world.brush.lockWidth",
        "world.brush.settings",
    ];
    for &id in &studio_brush_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= draw_studio_open.left() && r.right() <= draw_studio_open.right(), "Studio Brush `{id}` clipped at {size:?}: {r:?}");
    }
    assert_eq!(require_rect(&harness.ctx, size, "world.brush.lockWidth"), require_rect(&harness.ctx, size, "world.lockWidth"));
    assert_same_row(&harness.ctx, size, &studio_brush_ids, 2.0);
    assert_left_to_right(&harness.ctx, size, &studio_brush_ids, 0.0);
    let brush_texts = collect_shape_texts(&harness.output().shapes);
    assert!(brush_texts.iter().any(|t| t == "Brush Settings (F5)"), "missing Brush Settings (F5) label at {size:?}");
    assert!(brush_texts.iter().any(|t| t == "Size: Screen" || t == "Size: Canvas"), "missing Size: Screen/Canvas label at {size:?}");

    // Toggle Canvas/Screen width lock.
    let was_locked = harness.state().ui.world.tools.lock_width;
    click_control(harness, size, "world.brush.lockWidth");
    assert_ne!(harness.state().ui.world.tools.lock_width, was_locked, "Canvas/Screen lock button must toggle lock_width");

    // Studio w/ dock hidden reclaims full width.
    click_control(harness, size, "world.sidebar.toggle");
    assert!(harness.state().ui.world.sidebar_collapsed);
    let draw_studio_hidden = require_rect(&harness.ctx, size, "world.drawing");
    let studio_hidden_area = draw_studio_hidden.width() * draw_studio_hidden.height();
    assert!(
        studio_hidden_area > old_collapsed_area * 1.12,
        "Studio hidden area must reclaim >12% vs old collapsed at {size:?}: {studio_hidden_area} vs {old_collapsed_area}"
    );
}

#[test]
fn shared_canvas_option_b_chrome_line_coexistence_and_occlusion() {
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        assert_option_b_chrome_at_size(size);
    }

    // Floating pills block canvas strokes (`layer_id_at`) & suppress `world_probe` (`obscured`),
    // and leaving Shared Canvas (`world.open = false`) triggers `forget_controls`.
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, true, |app| {
        setup_world(app, WorldSetup { collapsed: true, remote_peers: 1, hidden_layers: 0b0000_0001, ..Default::default() });
    });
    settle_world_visual(&mut harness);

    let draw = require_rect(&harness.ctx, size, "world.drawing");
    let open_pt = draw.center();
    let canvas_layer = harness.ctx.layer_id_at(open_pt).expect("canvas layer at center");

    let zoom_pt = require_rect(&harness.ctx, size, "world.zoom").center();
    let f5_rect = require_rect(&harness.ctx, size, "world.brush.settings");
    let studio_pill_pad = pos2(f5_rect.right() + 3.0, f5_rect.center().y);
    let reopen_pt = require_rect(&harness.ctx, size, "world.sidebar.toggle").center();
    for (label, pt) in [("spatial HUD zoom", zoom_pt), ("Studio pill margin", studio_pill_pad), ("reopen handle", reopen_pt)] {
        let hit_layer = harness.ctx.layer_id_at(pt);
        assert_ne!(hit_layer, Some(canvas_layer), "{label} at {pt:?} must have an overlay layer above canvas ({canvas_layer:?})");
    }

    // Dragging on the spatial HUD zoom label & Studio pill frame margin must NOT start a canvas stroke draft.
    assert!(!harness.state().ui.world.unfinished());
    for pt in [zoom_pt, studio_pill_pad] {
        pointer_btn(&mut harness, pt, PointerButton::Primary, true, Modifiers::NONE);
        harness.event(Event::PointerMoved(pt + vec2(10.0, 0.0)));
        harness.step();
        assert!(!harness.state().ui.world.unfinished(), "pressing/dragging on floating pill at {pt:?} must not start a world stroke");
        pointer_btn(&mut harness, pt + vec2(10.0, 0.0), PointerButton::Primary, false, Modifiers::NONE);
        harness.run_steps(2);
    }

    // Verify `world_probe.obscured` suppresses capture under floating HUD pill while unobstructed canvas emits capture.
    let _gpu = photocraft_testkit::gpu_lock();
    let canvas_id = harness.state().session.worlds.active.as_ref().expect("active").info.canvas;
    let sender_id = harness.state().session.worlds.peers[0].profile;

    let arm_and_check_shot = |harness: &mut Wave4Harness, pt: Pos2| -> bool {
        let (outcome, rx) = send_control(
            harness,
            "ui.worldProbe",
            json!({ "action": "arm", "canvas": canvas_id.as_str(), "sender": sender_id.as_str(), "x": pt.x, "y": pt.y, "excludedStrokes": [] }),
        );
        match outcome {
            control::Outcome::Deferred => {}
            control::Outcome::Done(v) => panic!("expected deferred worldProbe arm at {pt:?}, got {v} (reply={:?})", rx.try_recv()),
            _ => panic!("expected deferred worldProbe arm at {pt:?}, got unexpected Outcome (reply={:?})", rx.try_recv()),
        }
        let mut saw_cmd = false;
        for _ in 0..8 {
            harness.step();
            if output_has_screenshot_cmd(harness) {
                saw_cmd = true;
                break;
            }
        }
        // Cancel the active probe via inspect/token or sequential token (`next_id - 1`).
        let token = harness.state().ui.next_id.saturating_sub(1);
        let _ = send_control(harness, "ui.worldProbe", json!({ "action": "cancel", "token": token }));
        harness.run_steps(2);
        saw_cmd
    };
    assert!(!arm_and_check_shot(&mut harness, zoom_pt), "world_probe must NOT issue capture while obscured by spatial HUD");
    assert!(!arm_and_check_shot(&mut harness, reopen_pt), "world_probe must NOT issue capture while obscured by reopen dock handle");
    assert!(arm_and_check_shot(&mut harness, open_pt), "world_probe SHOULD issue capture on unobstructed settled canvas point");

    assert!(!arm_and_check_shot(&mut harness, studio_pill_pad), "world_probe must NOT issue capture while obscured by Studio pill");

    // Verify `forget_controls` cleans up rects when leaving Shared Canvas (`world.open = false`).
    click_control(&mut harness, size, "world.syncPill");
    harness.state_mut().ui.world.canvas_gallery_open = true;
    harness.run_steps(3);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.canvasGallery.close").is_some());
    harness.state_mut().ui.world.open = false;
    harness.run_steps(3);
    assert!(!harness.state().ui.world.canvas_gallery_open);
    assert!(!harness.state().ui.world.share_modal_open);
    for id in [
        "world.home",
        "world.canvasMenu",
        "world.activeName",
        "world.syncPill",
        "world.revision",
        "world.share",
        "world.tool.brush",
        "world.tool.line",
        "world.tool.blender",
        "world.color",
        "komaphone.world.undo",
        "world.dock.tab.draw",
        "world.dock.tab.world",
        "dock.split.0",
        "dock.split.1",
        "world.section.layers",
        "world.layer.0.select",
        "world.hud.bookmarks",
        "world.zoom",
        "world.canvasGallery.close",
        "world.drawing",
    ] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none(), "stale rect `{id}` after leaving Shared Canvas");
    }
}

// ========================================================================= 2. Hideable Right Dock, Layers, Colors, World, States & Transport

#[test]
fn shared_canvas_right_dock_layers_colors_world_and_transport() {
    let size = vec2(1280.0, 720.0);
    let tmp = tempfile::tempdir().expect("worlds tempdir");
    let path = tmp.path().join("worlds.sqlite");
    let mut harness = build_harness(size, false, move |app| {
        setup_world(
            app,
            WorldSetup {
                studio_mode: false,
                collapsed: false,
                locked_layer0: false,
                active_layer: 3,
                hidden_layers: 0,
                worlds_path: Some(path),
                ..Default::default()
            },
        );
    });

    // Studio-only dock defaults open; clicking hide (`»`) collapses it; clicking reopen (`«`) restores it.
    assert!(!harness.state().ui.world.sidebar_collapsed);
    require_rect(&harness.ctx, size, "world.dock.tab.draw");
    click_control(&mut harness, size, "world.sidebar.toggle");
    assert!(harness.state().ui.world.sidebar_collapsed);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.dock.tab.draw").is_none());
    click_control(&mut harness, size, "world.sidebar.toggle");
    assert!(!harness.state().ui.world.sidebar_collapsed);
    assert_eq!(harness.state().ui.world.active_drawer, WorldDockTab::Draw);
    let dock_left = size.x - WORLD_RIGHT_DOCK_WIDTH;
    let tab_ids = ["world.dock.tab.draw", "world.dock.tab.world", "world.sidebar.toggle"];
    for &id in &tab_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= dock_left - 1.0 && r.right() <= size.x + 0.5, "dock header `{id}` outside 270px dock: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, &tab_ids, 0.0);

    // Draw tab stacks Color (top) -> split -> Layers (middle) -> split -> Brush Presets (bottom).
    // Verify `f32` `color_field_fill_id` (not `f64`), Color Wheel mesh, split handles, and presets pane at 720p.
    let fill_id = Id::unique("color-field-fill-height");
    let fill_f32 = harness.ctx.data(|d| d.get_temp::<f32>(fill_id));
    let fill_f64 = harness.ctx.data(|d| d.get_temp::<f64>(fill_id));
    assert!(fill_f32.is_some_and(|v| (60.0..=268.0).contains(&v)), "expected bounded f32 color_field_fill_id, got {fill_f32:?}");
    assert!(fill_f64.is_none(), "unexpected f64 color_field_fill_id: {fill_f64:?}");
    let meshes = collect_colored_mesh_bounds(&harness.output().shapes);
    let wheel_mesh = meshes
        .iter()
        .copied()
        .find(|r| r.left() >= dock_left - 1.0 && r.right() <= size.x + 1.0 && r.width() >= 60.0 && r.height() >= 60.0)
        .expect("missing Color Wheel mesh inside right dock at 720p");
    let split0 = require_rect(&harness.ctx, size, "dock.split.0");
    let split1 = require_rect(&harness.ctx, size, "dock.split.1");
    assert!(wheel_mesh.bottom() <= split0.top() + 30.0, "Color Wheel must sit above dock.split.0");
    assert!(split1.top() > split0.bottom() + 100.0, "Layers pane starved between split handles");
    require_rect(&harness.ctx, size, "dock.presets.filter");
    require_rect(&harness.ctx, size, "dock.presets.search");

    // Expand the Layers split so all 8 rows + below-stack notices sit inside the 720p viewport simultaneously
    // for UI-17 zero-shift verification.
    harness.state_mut().ui.komaphone.dock.splits.color = 0.20;
    harness.state_mut().ui.komaphone.dock.splits.layers = 0.62;
    harness.run_steps(4);

    let layers_hdr = require_rect(&harness.ctx, size, "world.section.layers");
    assert!(collect_shape_texts(&harness.output().shapes).iter().any(|t| t == "Layers (8)"));
    assert!(layers_hdr.left() >= dock_left);
    require_rect(&harness.ctx, size, "world.layer.opacity");
    require_rect(&harness.ctx, size, "world.layer.rename");

    let mut initial_tops = [0.0_f32; 8];
    let mut lowest_layer_bottom = 0.0_f32;
    for (layer_id, top_slot) in initial_tops.iter_mut().enumerate() {
        for suffix in ["eye", "lock", "up", "down"] {
            let r = require_rect(&harness.ctx, size, &format!("world.layer.{layer_id}.{suffix}"));
            assert!(r.width() >= 23.5 && r.height() >= 23.5, "layer {layer_id}.{suffix} target smaller than 24x24 pt: {r:?}");
            assert!(r.left() >= dock_left - 0.5 && r.right() <= size.x + 0.5, "layer {layer_id}.{suffix} outside dock: {r:?}");
        }
        let sel = require_rect(&harness.ctx, size, &format!("world.layer.{layer_id}.select"));
        *top_slot = sel.top();
        lowest_layer_bottom = lowest_layer_bottom.max(sel.bottom());
    }
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.hiddenLayersBadge").is_none());

    // Hide 2 layers (including active layer 3, and also lock layer 3) and assert ZERO vertical row shift!
    {
        let active = harness.state_mut().session.worlds.active.as_mut().expect("active");
        active.viewer.hidden_layers = 0b0000_1010; // layers 1 and 3
        let mut updated = (*active.display).clone();
        updated.layers[3].locked = true;
        active.display = Arc::new(updated);
    }
    harness.run_steps(4);
    for (layer_id, &expected_top) in initial_tops.iter().enumerate() {
        let sel = require_rect(&harness.ctx, size, &format!("world.layer.{layer_id}.select"));
        assert!((sel.top() - expected_top).abs() < 0.05, "UI-17 violation: layer {layer_id} shifted from {expected_top} to {}", sel.top());
    }
    let badge = require_rect(&harness.ctx, size, "world.hiddenLayersBadge");
    assert!(badge.top() >= lowest_layer_bottom + 2.0, "hiddenLayersBadge must sit strictly below 8-layer stack: {badge:?} vs {lowest_layer_bottom}");
    assert!(collect_shape_texts(&harness.output().shapes).iter().any(|t| t == "2 hidden — Show all"));

    // Restore default split and verify Swatches toggle inside the Color pane.
    harness.state_mut().ui.komaphone.dock.splits = Default::default();
    harness.run_steps(4);
    click_control(&mut harness, size, "studio.sidebar.swatches");
    assert!(harness.state().ui.komaphone.studio_swatches_tab);

    // World tab: bookmarks, review, tours, media, export, canvas options.
    click_control(&mut harness, size, "world.dock.tab.world");
    assert_eq!(harness.state().ui.world.active_drawer, WorldDockTab::World);
    for id in [
        "world.section.bookmarks",
        "komaphone.world.bookmark",
        "world.section.review",
        "world.section.tours",
        "world.section.media",
        "world.section.export",
        "world.section.canvas",
    ] {
        require_rect(&harness.ctx, size, id);
    }
    // Collapse Bookmarks and allow CollapsingHeader open/close animations to settle before checking bottom controls.
    click_control(&mut harness, size, "world.section.bookmarks");
    harness.run_steps(10);
    click_control(&mut harness, size, "world.section.canvas");
    harness.run_steps(12);
    for id in ["world.rename", "world.dock.openGallery", "world.dock.openShare", "komaphone.world.delete", "world.section.restore", "world.section.recovery"] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_some(), "missing World canvas-option control `{id}`");
    }

    assert_hidden_dock_transports_and_empty_states(&mut harness, size);
}

fn assert_hidden_dock_transports_and_empty_states(harness: &mut Wave4Harness, size: Vec2) {
    // Contextual bottom-center transport pill remains visible during Review, Tour, and Flight while dock is hidden.
    click_control(harness, size, "world.sidebar.toggle");
    assert!(harness.state().ui.world.sidebar_collapsed);
    for id in ["world.transport.pill", "world.transport.playPause", "world.transport.exit"] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_none());
    }

    let (cid, owner) = {
        let a = harness.state().session.worlds.active.as_ref().expect("active");
        (a.info.canvas, a.info.owner)
    };
    let check_transport_no_overlap = |harness: &Wave4Harness, label: &str| {
        let pill = require_rect(&harness.ctx, size, "world.transport.pill");
        let spatial_left = require_rect(&harness.ctx, size, "world.hud.layer").left();
        let spatial_top = require_rect(&harness.ctx, size, "world.hud.layer").top();
        let spatial_box = Rect::from_min_max(pos2(spatial_left, spatial_top), pos2(require_rect(&harness.ctx, size, "world.zoom").right(), size.y));
        assert!(!pill.intersects(spatial_box), "{label} transport pill overlaps spatial HUD: {pill:?} vs {spatial_box:?}");
    };

    // Review transport (dock is already collapsed above so spatial HUD shows active-layer badge too).
    {
        let a = harness.state_mut().session.worlds.active.as_mut().expect("active");
        let end = a.canonical.revision;
        a.viewer.review = Some(ReviewState {
            canvas: cid,
            viewer: owner,
            baseline_revision: 1,
            reviewed_revision: 1,
            interval: Some(Interval { start_exclusive: 1, end_inclusive: end, position: (end / 2).max(2), playing: false, speed: 1.0, fractional_ms: 0.0 }),
        });
    }
    harness.run_steps(4);
    for id in [
        "world.transport.pill",
        "world.transport.playPause",
        "world.transport.scrub",
        "world.transport.speed",
        "world.transport.markSeen",
        "world.transport.exit",
    ] {
        require_rect(&harness.ctx, size, id);
    }
    check_transport_no_overlap(harness, "Review");

    // Tour transport.
    {
        let a = harness.state_mut().session.worlds.active.as_mut().expect("active");
        a.viewer.review = None;
        let tour_id = TourId::new(&hex32(0x5555)).expect("tour id");
        let cam = coordinates::home(cid);
        let tour = Tour {
            id: tour_id,
            canvas: cid,
            name: "Overview".into(),
            revision: 1,
            stops: vec![
                TourStop { camera: cam.clone(), travel_ms: 0, pause_ms: 1000, target: None },
                TourStop { camera: cam, travel_ms: 2000, pause_ms: 1000, target: None },
            ],
        };
        let mut updated = (*a.display).clone();
        updated.tours.insert(tour_id, tour);
        a.display = Arc::new(updated);
        harness.state_mut().session.worlds.tour_playback = Some(TourPlayback { tour: tour_id, tour_revision: 1, elapsed_ms: 1200, playing: false });
    }
    harness.run_steps(4);
    for id in ["world.transport.pill", "world.transport.playPause", "world.transport.scrub", "world.transport.exit"] {
        require_rect(&harness.ctx, size, id);
    }
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.transport.speed").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.transport.markSeen").is_none());
    check_transport_no_overlap(harness, "Tour");

    // Flight transport.
    harness.state_mut().session.worlds.tour_playback = None;
    let home = coordinates::home(cid);
    let dest = coordinates::target(cid, coordinates::point(&RegionKey::default(), [400.0, 200.0]).expect("pt"), 0, 1.5).expect("cam");
    harness.state_mut().session.worlds.flight = Some(Flight { from: home, to: dest, elapsed: 0.4, duration: 1.2, paused: true });
    harness.run_steps(4);
    for id in ["world.transport.pill", "world.transport.playPause", "world.transport.exit"] {
        require_rect(&harness.ctx, size, id);
    }
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.transport.scrub").is_none());
    check_transport_no_overlap(harness, "Flight");

    // Empty-canvas state (connected, no active canvas).
    harness.state_mut().session.worlds.flight = None;
    harness.state_mut().session.worlds.active = None;
    harness.run_steps(3);
    for id in ["world.empty.gallery", "world.name", "komaphone.world.create"] {
        require_rect(&harness.ctx, size, id);
    }
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.local").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.drawing").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.tool.brush").is_none());

    // Disconnected state (no account).
    harness.state_mut().session.worlds.account = None;
    harness.run_steps(3);
    require_rect(&harness.ctx, size, "world.disconnected.signIn");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.disconnected.localCanvases").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.empty.gallery").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.drawing").is_none());
}

// ========================================================================= 3. Canvas Gallery & Share/Members Modals

fn assert_canvas_gallery_modal_controls(ctx: &egui::Context, size: Vec2) {
    for id in [
        "world.return",
        "world.canvasGallery.close",
        "world.name",
        "komaphone.world.create",
        "komaphone.world.list",
        "world.section.trash",
        "world.section.restore",
        "world.section.accept",
    ] {
        require_rect(ctx, size, id);
    }
    assert!(komaphone_workspace::control_rect(ctx, "world.gallery.shared").is_none());
    assert!(komaphone_workspace::control_rect(ctx, "world.local").is_none());
}

#[test]
fn shared_canvas_gallery_and_share_modals() {
    let size = vec2(1280.0, 720.0);
    let tmp = tempfile::tempdir().expect("worlds tempdir");
    let path = tmp.path().join("worlds.sqlite");
    let mut harness = build_harness(size, false, move |app| {
        let ids = setup_world(
            app,
            WorldSetup { name: "Studio Mural", studio_mode: true, remote_peers: 6, include_self_peer: true, worlds_path: Some(path), ..Default::default() },
        );
        for i in 2..=6u128 {
            let cid = CanvasId::new(&hex32(0xA000 + i)).expect("cid");
            app.session.worlds.items.push(CanvasSummary {
                canvas: cid,
                owner: if i % 2 == 0 { ids.owner } else { ids.peer_profiles[0] },
                name: format!("Canvas Board {i}"),
                initial_name: format!("Canvas Board {i}"),
                revision: i as u64 * 3,
                epoch: 1,
                updated_ms: 1_795_100_000_000 + i as u64 * 1000,
                import_origin: None,
            });
        }
        let trashed_id = CanvasId::new(&hex32(0xAA99)).expect("trashed");
        app.session.worlds.trash.push(TrashedCanvas {
            canvas: trashed_id,
            name: "Old Draft Mural".into(),
            revision: 4,
            deleted_at_ms: 1_795_000_000_000,
            owner_epoch: 2,
        });
        app.session.worlds.invitation = Some(json!({
            "canvas": ids.canvas.as_str(),
            "id": hex32(0xF101),
            "secret": "ephemeral-secret",
            "short_code": "WXYZ1234"
        }));
    });
    harness.state_mut().session.worlds.error = None;
    harness.state_mut().ui.world.message = None;
    harness.run_steps(2);

    // Open Canvas Gallery via `world.canvasMenu`.
    click_control(&mut harness, size, "world.canvasMenu");
    assert!(harness.state().ui.world.canvas_gallery_open);
    assert_canvas_gallery_modal_controls(&harness.ctx, size);

    // 6 grid cards: non-overlapping, up to 4 columns.
    let card_rects: Vec<Rect> =
        harness.state().session.worlds.items.iter().map(|item| require_rect(&harness.ctx, size, &format!("world.open.{}", item.canvas.as_str()))).collect();
    assert_eq!(card_rects.len(), 6);
    for i in 0..card_rects.len() {
        for j in (i + 1)..card_rects.len() {
            assert!(!card_rects[i].intersects(card_rects[j]), "gallery cards overlap: {:?} vs {:?}", card_rects[i], card_rects[j]);
        }
    }
    let first_row_y = card_rects[0].top();
    let first_row_count = card_rects.iter().filter(|r| (r.top() - first_row_y).abs() < 0.5).count();
    assert_eq!(first_row_count, 4, "expected 4 columns inside 760px Canvas Gallery modal at 1280x720");
    let first_cid = harness.state().session.worlds.items[0].canvas;
    let first_thumb = require_rect(&harness.ctx, size, &format!("world.thumbnail.{}", first_cid.as_str()));
    assert!(
        (144.0..=160.5).contains(&first_thumb.width()) && (90.0..=100.5).contains(&first_thumb.height()),
        "expected scaled 16:10 canvas gallery thumbnail (not tiny 64x40): {first_thumb:?}"
    );

    // Expand Trash & verify restore button (wait for CollapsingHeader open animation).
    let trashed_id = harness.state().session.worlds.trash[0].canvas;
    click_control(&mut harness, size, "world.section.trash");
    harness.run_steps(12);
    assert!(komaphone_workspace::control_rect(&harness.ctx, &format!("world.undelete.{}", trashed_id.as_str())).is_some());

    // Collapse Trash, then expand Join by invite code & verify HIC-09 masking + redaction.
    click_control(&mut harness, size, "world.section.trash");
    harness.run_steps(10);
    click_control(&mut harness, size, "world.section.accept");
    harness.run_steps(12);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.invitation").is_some());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.invitation.reveal").is_some());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.invitation.preview").is_some());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.invitation.accept").is_some());
    harness.state_mut().ui.world.accept_code = "SUPER-SECRET-INVITE-42".into();
    harness.run_steps(2);
    let dbg = format!("{:?}", harness.state().ui.world);
    assert!(!dbg.contains("SUPER-SECRET-INVITE-42"), "WorldUi Debug leaked accept_code: {dbg}");
    assert!(dbg.contains("<redacted>"));
    let inspected = control::inspect(harness.state(), &harness.ctx).to_string();
    assert!(!inspected.contains("SUPER-SECRET-INVITE-42"), "control::inspect leaked accept_code");

    // Escape dismisses Canvas Gallery modal.
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(!harness.state().ui.world.canvas_gallery_open, "Escape must dismiss Canvas Gallery modal");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.canvasGallery.close").is_none());

    // Open Share & Members modal via `world.share`.
    click_control(&mut harness, size, "world.share");
    assert!(harness.state().ui.world.share_modal_open);
    for id in [
        "world.shareModal.close",
        "world.peerLabels",
        "world.section.people",
        "world.people.refresh",
        "world.invitation.copyCode",
        "world.invitation.copyLink",
        "world.invitation.copy",
    ] {
        require_rect(&harness.ctx, size, id);
    }

    // Dynamic list > 4 peers (7 members total), `[Locate]` excludes self.
    assert_eq!(harness.state().session.worlds.members.len(), 7);
    let owner = harness.state().session.worlds.account.as_ref().expect("account").profile;
    assert!(komaphone_workspace::control_rect(&harness.ctx, &format!("world.member.locate.{}", owner.as_str())).is_none(), "self must NOT have [Locate]");
    let peer_ids: Vec<OwnerId> = harness.state().session.worlds.members.iter().filter(|m| !m.owner).map(|m| m.profile).collect();
    assert_eq!(peer_ids.len(), 6);
    let visible_locates: Vec<OwnerId> = peer_ids
        .iter()
        .copied()
        .filter(|p| komaphone_workspace::control_rect(&harness.ctx, &format!("world.member.locate.{}", p.as_str())).is_some())
        .collect();
    assert!(visible_locates.len() >= 5, "expected >= 5 visible peer [Locate] buttons inside 240px scroll area, got {}", visible_locates.len());

    // Clicking [Locate] starts a camera flight to that peer.
    assert!(harness.state().session.worlds.flight.is_none());
    click_control(&mut harness, size, &format!("world.member.locate.{}", visible_locates[0].as_str()));
    assert!(harness.state().session.worlds.flight.is_some(), "clicking [Locate] must initiate peer camera flight");

    // `"Collaborator names"` checkbox toggles `show_peer_labels`.
    let before_labels = harness.state().ui.world.show_peer_labels;
    click_control(&mut harness, size, "world.peerLabels");
    assert_ne!(harness.state().ui.world.show_peer_labels, before_labels);

    // Escape dismisses Share & Members modal.
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(!harness.state().ui.world.share_modal_open, "Escape must dismiss Share modal");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.shareModal.close").is_none());
}

// ========================================================================= 4. Gallery 160x160 Grid, Storage Modal, Inspector & Inline Picker

fn populate_gallery_fixture(app: &mut PhotocraftApp) -> (RoomId, GameId, ProjectId) {
    app.ui.komaphone.home_open = false;
    app.ui.gallery.open = true;
    app.ui.gallery.section = GallerySection::Saved;
    app.ui.gallery.completed_filter = CompletedFilter::All;
    app.session.gallery.usage_bytes = (42.5_f64 * 1_048_576.0) as u64;
    app.session.gallery.quota_bytes = 200 * 1_048_576;

    let mut items = Vec::new();
    let saved_titles = [
        "Sunlit Harbor",
        "Pine Ridge",
        "Lantern Walk",
        "Paper Boat",
        "Cloud Tower",
        "Quiet Bakery",
        "Rainy Station",
        "Red Bicycle",
        "Mossy Bridge",
        "Harbor Dusk",
    ];
    for (idx, title) in saved_titles.iter().enumerate() {
        items.push(make_gallery_item(10 + idx as u64, title, "project", false, false));
    }
    let (game_manifest, room_id, game_id) = make_game_manifest(500, "Bouncing Cat Loop", Mode::Animation { rotations: 1 });
    items.push(make_gallery_item(500, "Bouncing Cat Loop", "animation", false, false));
    items.push(make_gallery_item(501, "Three-Headed Frog", "creature", false, false));
    items.push(make_gallery_item(600, "Unsaved Sketch", "project", true, false));
    items.push(make_gallery_item(700, "Old Thumbnail", "project", false, true));

    for (i, item) in items.iter().enumerate() {
        app.session.gallery.thumbnails.insert((item.id, item.draft), make_procedural_image(160, 160, i as u32));
    }
    let first_saved_id = items[0].id;
    app.session.gallery.items = items;
    app.session.gallery.active = Some(Arc::new(game_manifest));
    app.session.gallery.active_draft = false;
    app.session.gallery.image = Some(make_procedural_image(320, 240, 2));
    app.session.gallery.image_revision = 1;
    app.session.gallery.replay = Some(ReplayInfo {
        duration_ms: 400,
        baseline_only: false,
        missing: false,
        moments: vec![
            ReplayMoment { revision: 1, elapsed_ms: 0, command: "file.new".into(), kind: "baseline".into() },
            ReplayMoment { revision: 2, elapsed_ms: 200, command: "paint.stroke".into(), kind: "resolved".into() },
        ],
    });
    (room_id, game_id, first_saved_id)
}

fn measure_gallery_first_row_cols(size: Vec2) -> usize {
    let harness = build_harness(size, false, |app| {
        populate_gallery_fixture(app);
    });
    let saved_ids: Vec<ProjectId> =
        harness.state().session.gallery.items.iter().filter(|i| !i.draft && !i.trashed && i.kind == "project").map(|i| i.id).collect();
    let rects: Vec<Rect> =
        saved_ids.iter().filter_map(|id| komaphone_workspace::control_rect(&harness.ctx, &format!("gallery.item.{}.original", id.as_str()))).collect();
    assert!(rects.len() >= 8, "{size:?}: expected at least 8 rendered saved cards, got {}", rects.len());
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let inter = rects[i].intersect(rects[j]);
            assert!(inter.width() <= 0.1 || inter.height() <= 0.1, "{size:?}: overlapping gallery cards {:?} vs {:?}", rects[i], rects[j]);
        }
        assert!(rects[i].width() >= GALLERY_CARD_W - 0.5, "{size:?}: card width < 172: {:?}", rects[i]);
        // `remember_rect` intersects scrolled cards with the ScrollArea clip rect when partially visible at the bottom.
        if rects[i].bottom() < size.y - 16.0 {
            assert!(rects[i].height() >= GALLERY_CARD_H - 0.5, "{size:?}: unclipped card height < 223: {:?}", rects[i]);
        }
    }
    let top = rects[0].top();
    let first_row: Vec<Rect> = rects.iter().copied().filter(|r| (r.top() - top).abs() < 0.5).collect();
    for r in &first_row {
        assert!(r.height() >= GALLERY_CARD_H - 0.5, "{size:?}: first-row card height < 223: {r:?}");
    }
    if let Some(second) = rects.iter().find(|r| r.top() > top + 1.0) {
        assert!(second.top() >= rects[0].bottom() + GALLERY_CARD_GAP - 0.5, "{size:?}: row gap too small");
    }
    first_row.len()
}

#[test]
fn gallery_thumbnail_grid_storage_modal_inspector_and_place_picker() {
    let cols_1280 = measure_gallery_first_row_cols(vec2(1280.0, 720.0));
    let cols_1600 = measure_gallery_first_row_cols(vec2(1600.0, 900.0));
    assert!(cols_1280 >= 3, "expected >= 3 cols at 1280x720, got {cols_1280}");
    assert!(cols_1600 > cols_1280, "expected more columns at 1600x900 ({cols_1600}) than 1280x720 ({cols_1280})");

    let size = vec2(1280.0, 720.0);
    let (mut harness, _worlds_tmp) = {
        let tmp = tempfile::tempdir().expect("worlds tempdir");
        let path = tmp.path().join("worlds.sqlite");
        let h = build_harness(size, false, move |app| {
            let _ = populate_gallery_fixture(app);
            app.session.enable_worlds(path, Default::default()).expect("enable worlds");
        });
        (h, tmp)
    };

    // All 4 G1 section tabs work and render their respective controls.
    for (tab_id, expected, check_ctrl) in [
        ("gallery.section.completed", GallerySection::Completed, "gallery.completed.animation"),
        ("gallery.section.temp", GallerySection::Temp, "komaphone.gallery.clearTemp"),
        ("gallery.section.trash", GallerySection::Trash, "gallery.emptyTrash"),
        ("gallery.section.saved", GallerySection::Saved, "gallery.storage"),
    ] {
        click_control(&mut harness, size, tab_id);
        assert_eq!(harness.state().ui.gallery.section, expected);
        require_rect(&harness.ctx, size, check_ctrl);
    }

    // Import & Backups modal opens, shows quota, and dismisses on Escape.
    click_control(&mut harness, size, "gallery.storage");
    assert!(harness.state().ui.gallery.storage_open);
    for id in [
        "gallery.storagePath",
        "gallery.restoreDestination",
        "komaphone.gallery.import",
        "komaphone.gallery.backup",
        "komaphone.gallery.restore",
        "gallery.storage.close",
    ] {
        require_rect(&harness.ctx, size, id);
    }
    let modal_texts = collect_shape_texts(&harness.output().shapes);
    assert!(modal_texts.iter().any(|t| t == "Local storage" || t.contains("42.5 MiB / 200 MiB")), "missing quota text: {modal_texts:?}");
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(!harness.state().ui.gallery.storage_open, "Escape must dismiss Import & Backups modal");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "gallery.storage.close").is_none());

    // Grouped 3-row inspector: Primary / Creative reuse / Exports ordered vertically for completed game.
    let texts = collect_text_rects(&harness.output().shapes);
    let find_right = |needle: &str| {
        texts.iter().find(|(t, r)| r.left() > 800.0 && t == needle).map(|(_, r)| *r).unwrap_or_else(|| panic!("missing `{needle}` in inspector"))
    };
    let primary_r = find_right("Primary");
    let reuse_r = find_right("Creative reuse");
    let exports_r = find_right("Exports");
    assert!(primary_r.bottom() < reuse_r.top() && reuse_r.bottom() < exports_r.top(), "inspector groups misordered: {primary_r:?} {reuse_r:?} {exports_r:?}");
    for id in [
        "gallery.trash",
        "komaphone.gallery.remix",
        "gallery.remixStill",
        "gallery.world",
        "gallery.worldStill",
        "gallery.exportName",
        "gallery.export.gif",
        "gallery.export.png",
    ] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, id).is_some(), "missing inspector control `{id}`");
    }

    // Also verify `Drawing replay` mode renders cleanly under AccessKit a11y checks before toggling back.
    click_control(&mut harness, size, "gallery.replayMode");
    require_rect(&harness.ctx, size, "gallery.replayPlay");
    click_control(&mut harness, size, "gallery.finishedMode");

    assert_gallery_place_picker_flows(&mut harness, size);
}

fn assert_gallery_place_picker_flows(harness: &mut Wave4Harness, size: Vec2) {
    // Inline `Place in Shared Canvas` picker: 1) signed-out gate.
    assert!(!harness.state().session.worlds.connected());
    click_control(harness, size, "gallery.world");
    require_rect(&harness.ctx, size, "gallery.world.signIn");
    click_control(harness, size, "gallery.world.signIn");
    assert!(harness.state().ui.account.modal_open);
    assert_eq!(harness.state().ui.account.post_sign_in, Some(PostSignInTarget::SharedCanvases));
    harness.state_mut().ui.account.modal_open = false;
    harness.state_mut().ui.account.post_sign_in = None;
    harness.run_steps(2);

    // 2) Signed in, empty canvas list -> `gallery.world.openEmpty`.
    let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2000)).expect("dev");
    harness.state_mut().session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
    harness.state_mut().session.worlds.items.clear();
    set_signed_in_profile(harness.state_mut(), make_participant(0, "Maya"), true);
    harness.run_steps(2);
    click_control(harness, size, "gallery.world");
    assert!(collect_shape_texts(&harness.output().shapes).iter().any(|t| t == "No shared canvases yet."));
    click_control(harness, size, "gallery.world.openEmpty");
    assert!(harness.state().ui.world.open);
    assert!(!harness.state().ui.gallery.open);
    assert_eq!(harness.state().ui.world.active_drawer, WorldDockTab::World);
    assert!(!harness.state().ui.world.sidebar_collapsed);
    assert!(harness.state().ui.world.source.as_ref().is_some_and(|s| s.frame.is_none()));

    // 3) Return to Gallery with 3 canvases (`c1`, `c2`, `c3`, `c1` currently active) and pick `c2`.
    let c1 = CanvasId::new(&hex32(0xC001)).expect("c1");
    let c2 = CanvasId::new(&hex32(0xC002)).expect("c2");
    let c3 = CanvasId::new(&hex32(0xC003)).expect("c3");
    let (s1, w1) = make_sample_world(c1, owner, dev, "Alpha Canvas", 0, false);
    let (s2, w2) = make_sample_world(c2, owner, dev, "Target Beta Canvas", 1, false);
    let (s3, _w3) = make_sample_world(c3, owner, dev, "Gamma Canvas", 2, false);
    let make_canvas = |info: CanvasSummary, world: Arc<WorldState>| Canvas {
        viewer: Viewer { camera: coordinates::home(info.canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        info,
        canonical: Arc::clone(&world),
        display: world,
        pending: 0,
        notice: None,
    };
    {
        let st = harness.state_mut();
        st.session.world_open(c1).expect("open c1");
        st.session.worlds.items = vec![s1.clone(), s2.clone(), s3];
        st.session.worlds.active = Some(make_canvas(s1, w1.clone()));
        st.ui.world.open = false;
        st.ui.world.source = None;
        st.ui.world.active_drawer = WorldDockTab::Draw;
        st.ui.world.sidebar_collapsed = true;
        st.ui.gallery.open = true;
    }
    harness.run_steps(4);
    click_control(harness, size, "gallery.world");
    for cid in [c1, c2, c3] {
        require_rect(&harness.ctx, size, &format!("gallery.world.pick.{}", cid.as_str()));
    }
    click_control(harness, size, &format!("gallery.world.pick.{}", c2.as_str()));
    assert!(harness.state().ui.world.open, "picking a canvas must open Shared Canvases");
    assert!(!harness.state().ui.gallery.open);
    assert_eq!(harness.state().ui.world.active_drawer, WorldDockTab::World, "must switch right dock to World tab");
    assert!(!harness.state().ui.world.sidebar_collapsed, "must reveal right dock when placing artwork");
    let src = harness.state().ui.world.source.as_ref().expect("source must be set");
    assert_eq!(src.frame, None, "Place in Shared Canvas must pass frame = None");
    // Prove `komaphone.world.open` selected `c2` (not `c1` or `c3`): `world_edit` checks `selected == Some(canvas)`.
    {
        let st = harness.state_mut();
        st.session.worlds.active = Some(make_canvas(s2.clone(), w2.clone()));
        let ok_c2 = st.session.world_edit(
            c2,
            Edit::UpdateLayer {
                layer: 0,
                name: "L0".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: w2.layers_revision,
            },
        );
        assert!(ok_c2.is_ok(), "expected `c2` to be the selected canvas after picker selection, got {ok_c2:?}");
        let err_c1 = st.session.world_edit(
            c1,
            Edit::UpdateLayer {
                layer: 0,
                name: "L0".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: w1.layers_revision,
            },
        );
        assert!(err_c1.is_err(), "`c1` must NOT be selected after picking `c2`");
    }

    // 4) `Place still` picking already-active `c2` sets `frame = Some(...)` and switches to `World` tab.
    {
        let st = harness.state_mut();
        st.session.worlds.active = Some(make_canvas(s2, w2));
        st.ui.world.open = false;
        st.ui.world.source = None;
        st.ui.world.active_drawer = WorldDockTab::Draw;
        st.ui.komaphone.studio_mode = true;
        st.ui.world.sidebar_collapsed = true;
        st.ui.gallery.open = true;
        st.ui.gallery.frame = 1;
    }
    harness.run_steps(4);
    click_control(harness, size, "gallery.worldStill");
    click_control(harness, size, &format!("gallery.worldStill.pick.{}", c2.as_str()));
    assert!(harness.state().ui.world.open);
    assert_eq!(harness.state().session.worlds.active.as_ref().map(|a| a.info.canvas), Some(c2));
    assert_eq!(harness.state().ui.world.active_drawer, WorldDockTab::World);
    assert!(!harness.state().ui.world.sidebar_collapsed, "must uncollapse Studio right dock");
    assert_eq!(harness.state().ui.world.source.as_ref().and_then(|s| s.frame), Some(1));
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.source.clear").is_some(), "Place Gallery Artwork card must appear in World tab");
}

// ========================================================================= Visual QA Offscreen Screenshot Capture (11 PNGs)

fn render_screenshot(
    out_dir: &Path,
    filename: &str,
    size: Vec2,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
    after_init: impl FnOnce(&mut Wave4Harness),
) {
    let mut harness = build_harness(size, true, configure);
    after_init(&mut harness);
    harness.run_steps(6);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!(img.width(), size.x as u32);
    assert_eq!(img.height(), size.y as u32);
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[derive(Default)]
struct MemCreds(Mutex<BTreeMap<(String, String), String>>);
impl photocraft_room_client::CredentialStore for MemCreds {
    fn get(&self, ns: &str, key: &str) -> photocraft_room_client::Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(&(ns.into(), key.into())).cloned())
    }
    fn set(&self, ns: &str, key: &str, secret: &str) -> photocraft_room_client::Result<()> {
        self.0.lock().unwrap().insert((ns.into(), key.into()), secret.into());
        Ok(())
    }
    fn remove(&self, ns: &str, key: &str) -> photocraft_room_client::Result<()> {
        self.0.lock().unwrap().remove(&(ns.into(), key.into()));
        Ok(())
    }
}

#[test]
fn wave4_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_WAVE4_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

    // 1 & 2: world-simple-1280x720.png and world-simple-1600x900.png
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_screenshot(
            &out_dir,
            &format!("world-simple-{tag}.png"),
            size,
            |app| {
                setup_world(app, WorldSetup { name: "Weekend Mural", studio_mode: false, remote_peers: 2, active_layer: 5, ..Default::default() });
                app.run("tools.setColors", json!({ "foreground": [0.22, 0.56, 0.84, 1.0], "background": [0.95, 0.84, 0.56, 1.0] })).expect("colors");
                app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 24.0, "opacity": 0.90 } })).expect("brush");
            },
            settle_world_visual,
        );
    }

    // 3 & 4: world-studio-layers-1280x720.png and world-studio-layers-1600x900.png (>= 1 hidden layer)
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_screenshot(
            &out_dir,
            &format!("world-studio-layers-{tag}.png"),
            size,
            |app| {
                setup_world(
                    app,
                    WorldSetup {
                        name: "Weekend Mural",
                        studio_mode: true,
                        collapsed: false,
                        locked_layer0: true,
                        active_layer: 5,
                        hidden_layers: 0b1000_0001, // Background Wash (locked) + Sketch Notes hidden
                        remote_peers: 2,
                        ..Default::default()
                    },
                );
                app.ui.world.active_drawer = WorldDockTab::Draw;
                app.run("tools.setColors", json!({ "foreground": [0.86, 0.36, 0.24, 1.0], "background": [0.95, 0.92, 0.82, 1.0] })).expect("colors");
                app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 18.0, "opacity": 0.92, "hardness": 0.85 } })).expect("brush");
            },
            settle_world_visual,
        );
    }

    // 5: world-studio-colors-1280x720.png (Colors tab + Blender inline 5-pill strip)
    render_screenshot(
        &out_dir,
        "world-studio-colors-1280x720.png",
        vec2(1280.0, 720.0),
        |app| {
            setup_world(app, WorldSetup { name: "Weekend Mural", studio_mode: true, collapsed: false, remote_peers: 1, ..Default::default() });
            app.ui.world.active_drawer = WorldDockTab::Draw;
            app.ui.world.tool = WorldTool::Blender;
            app.run("tools.setColors", json!({ "foreground": [0.22, 0.58, 0.86, 1.0], "background": [0.96, 0.78, 0.32, 1.0] })).expect("colors");
            app.run("tools.setBrush", json!({ "preset": "Blender Basic", "brush": { "size": 36.0, "opacity": 0.85 } })).expect("blender");
        },
        settle_world_visual,
    );

    // 6: world-transport-hidden-dock-1280x720.png (dock hidden + active Review transport pill)
    {
        let mut harness = build_harness(vec2(1280.0, 720.0), true, |app| {
            let ids = setup_world(app, WorldSetup { name: "Weekend Mural", studio_mode: true, collapsed: true, remote_peers: 2, ..Default::default() });
            let active = app.session.worlds.active.as_mut().expect("active");
            active.viewer.bookmarks.push(Bookmark { name: "Main Arch".into(), camera: coordinates::home(ids.canvas) });
            let end = active.canonical.revision;
            active.viewer.review = Some(ReviewState {
                canvas: ids.canvas,
                viewer: ids.owner,
                baseline_revision: 1,
                reviewed_revision: 1,
                interval: Some(Interval {
                    start_exclusive: 1,
                    end_inclusive: end,
                    position: end.saturating_sub(1).max(2),
                    playing: false,
                    speed: 1.0,
                    fractional_ms: 0.0,
                }),
            });
        });
        // Wait for the initial review checkpoint (`next_view_checkpoint`, 0.5 s cadence) to fire and
        // clear the offline-worker notice so the rendered frame has no transient fade-in toast.
        settle_world_visual(&mut harness);
        for _ in 0..40 {
            harness.step();
            if harness.state().ui.world.message.is_some() || harness.state().session.worlds.error.is_some() {
                harness.state_mut().ui.world.message = None;
                harness.state_mut().session.worlds.error = None;
                harness.run_steps(2);
                if komaphone_workspace::control_rect(&harness.ctx, "world.toast").is_none() {
                    break;
                }
            }
        }
        assert!(komaphone_workspace::control_rect(&harness.ctx, "world.toast").is_none(), "expected no transient toast in review transport screenshot");
        let img = harness.render().expect("wgpu offscreen render");
        img.save(out_dir.join("world-transport-hidden-dock-1280x720.png")).expect("save review transport png");
    }

    // 7: world-canvas-gallery-modal-1280x720.png (with real rendered 160x100 thumbnails for 3 canvases + 3 more)
    {
        let tmp = tempfile::tempdir().expect("thumb tmp");
        let mut room = photocraft_room_client::Outbox::open(tmp.path().join("room.sqlite"), Box::<MemCreds>::default()).expect("outbox");
        room.configure("https://wave4-thumb.invalid", "Maya").expect("configure");
        let pair = room.next().expect("next").expect("pair");
        room.acknowledge(&pair, &photocraft_engine::party::protocol::RpcResponse::Paired { participant: room.status().profile.expect("profile") })
            .expect("ack");
        let access = photocraft_room_client::world_worker::WorldAccess::from_room(&room).expect("access").expect("some");
        let owner = access.scope().profile;
        let dev = access.scope().device;
        let thumb_dir = tmp.path().join("thumbs");
        let assets_dir = tmp.path().join("assets");

        let names = ["Weekend Mural", "Sunset Rooftop", "Deep Sea Study", "Character Sheet", "Comics Page 4", "Quick Warmups"];
        let worlds: Vec<(CanvasSummary, Arc<WorldState>)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| make_sample_world(CanvasId::new(&hex32(0xB100 + i as u128)).expect("cid"), owner, dev, name, i as u8, false))
            .collect();
        let worlds_clone = worlds.clone();

        render_screenshot(
            &out_dir,
            "world-canvas-gallery-modal-1280x720.png",
            vec2(1280.0, 720.0),
            move |app| {
                app.session.enable_world_assets(assets_dir).expect("assets");
                app.session.enable_world_thumbnails(thumb_dir, None).expect("thumbs");
                app.session.thumbnail_access(Some(&access));
                app.session.worlds.account = Some(Account { endpoint: "https://wave4-thumb.invalid".into(), profile: owner, device: dev });
                app.session.worlds.people = vec![Person { profile: owner, display_name: "Maya".into() }];
                app.session.worlds.members = vec![Member { profile: owner, owner: true }];
                app.session.worlds.items = worlds_clone.iter().map(|(s, _)| s.clone()).collect();
                app.session.worlds.trash.push(TrashedCanvas {
                    canvas: CanvasId::new(&hex32(0xBB99)).expect("tid"),
                    name: "Old Draft".into(),
                    revision: 3,
                    deleted_at_ms: 1_795_000_000_000,
                    owner_epoch: 1,
                });
                app.session.thumbnail_catalog_changed();
                let (s0, w0) = worlds_clone[0].clone();
                app.session.worlds.active = Some(Canvas {
                    viewer: Viewer { camera: coordinates::home(s0.canvas), bookmarks: vec![], review: None, active_layer: 5, hidden_layers: 0 },
                    info: s0,
                    canonical: Arc::clone(&w0),
                    display: w0,
                    pending: 0,
                    notice: None,
                });
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
                app.ui.komaphone.enabled = true;
                app.ui.komaphone.home_open = false;
                app.ui.komaphone.studio_mode = true;
                app.ui.world.open = true;
            },
            move |harness| {
                // Generate real 160x100 thumbnails for the first 3 canvases by activating each briefly.
                for (summary, world_arc) in worlds.iter().take(4).rev() {
                    harness.state_mut().session.worlds.active = Some(Canvas {
                        viewer: Viewer { camera: coordinates::home(summary.canvas), bookmarks: vec![], review: None, active_layer: 5, hidden_layers: 0 },
                        info: summary.clone(),
                        canonical: Arc::clone(world_arc),
                        display: Arc::clone(world_arc),
                        pending: 0,
                        notice: None,
                    });
                    for _ in 0..40 {
                        harness.run_steps(2);
                        if harness.state_mut().session.world_thumbnail(summary.canvas).ok().flatten().is_some() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(8));
                    }
                }
                settle_world_visual(harness);
                harness.state_mut().ui.world.canvas_gallery_open = true;
                harness.run_steps(6);
            },
        );
    }

    // 8: world-share-modal-1280x720.png (> 4 peers)
    render_screenshot(
        &out_dir,
        "world-share-modal-1280x720.png",
        vec2(1280.0, 720.0),
        |app| {
            let ids = setup_world(
                app,
                WorldSetup { name: "Weekend Mural", studio_mode: true, collapsed: false, remote_peers: 6, include_self_peer: true, ..Default::default() },
            );
            app.session.worlds.invitation = Some(json!({
                "canvas": ids.canvas.as_str(),
                "id": hex32(0xF202),
                "secret": "sample-secret",
                "short_code": "KMPN4829"
            }));
        },
        |harness| {
            settle_world_visual(harness);
            // Open after `sync_account_transition` settles the initial account so it is not reset.
            harness.state_mut().ui.world.share_modal_open = true;
            harness.run_steps(6);
        },
    );

    // 9 & 10: gallery-grid-1280x720.png and gallery-grid-1600x900.png
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_screenshot(
            &out_dir,
            &format!("gallery-grid-{tag}.png"),
            size,
            |app| {
                let _ = populate_gallery_fixture(app);
                app.ui.gallery.section = GallerySection::Saved;
                app.session.gallery.active = Some(Arc::new(make_project_manifest(10, "Sunlit Harbor")));
                app.session.gallery.image = Some(make_procedural_image(360, 260, 0));
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
            },
            |harness| {
                harness.run_steps(4);
            },
        );
    }

    // 11: gallery-place-picker-1280x720.png (Place in Shared Canvas popup open)
    render_screenshot(
        &out_dir,
        "gallery-place-picker-1280x720.png",
        vec2(1280.0, 720.0),
        |app| {
            let _ = populate_gallery_fixture(app);
            app.ui.gallery.section = GallerySection::Completed;
            let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
            let dev = WorldDeviceId::new(&hex32(0x2000)).expect("dev");
            app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device: dev });
            app.session.worlds.items = ["Weekend Mural", "Sunset Rooftop", "Deep Sea Study", "Character Sheet"]
                .iter()
                .enumerate()
                .map(|(i, name)| make_sample_world(CanvasId::new(&hex32(0xD100 + i as u128)).expect("cid"), owner, dev, name, i as u8, false).0)
                .collect();
            set_signed_in_profile(app, make_participant(0, "Maya"), true);
        },
        |harness| {
            let size = vec2(1280.0, 720.0);
            click_control(harness, size, "gallery.world");
            harness.run_steps(4);
        },
    );
}

// ========================================================================= Batch 5: Enlarged Gallery Viewer, Corpse Part Zoom & Timelapse Sliders

fn make_variable_corpse_fixture(project_seed: u64, title: &str, heights: [u32; 3]) -> (GalleryManifest, RoomView, GameId, Arc<RoomImage>) {
    let pid = ProjectId::new(&hex32(u128::from(project_seed))).expect("pid");
    let game = GameId::new(&hex32(0x5500 + u128::from(project_seed))).expect("game");
    let room_id = RoomId::new(&hex32(0x6600 + u128::from(project_seed))).expect("room");
    let authors = [make_participant(0, "Maya"), make_participant(1, "Alex"), make_participant(2, "Sam")];
    let asset = |n: u128| AssetRef { hash: AssetHash::new(&hex64(n)).expect("hash"), bytes: 256 };
    let mut reveal = Vec::new();
    for chain in 0..3u8 {
        for (round, &h) in heights.iter().enumerate() {
            let round = round as u8;
            let assignment = Assignment {
                id: AssignmentId { game, chain, round },
                player: authors[usize::from((chain + round) % 3)].id,
                project: ProjectId::new(&hex32(0xA000 + u128::from(chain) * 3 + u128::from(round))).expect("p"),
            };
            let checkpoint = CheckpointRef { id: CheckpointId::new(assignment.project.as_str()).expect("cp"), asset: asset(2) };
            let img_asset = asset(100 + u128::from(chain) * 3 + u128::from(round));
            reveal.push(RevealedEntry::Artwork {
                assignment,
                revision: 1,
                image: img_asset,
                checkpoint,
                replay: Box::new(ReplayRef {
                    id: ReplayId::new(&hex32(0xA500 + u128::from(round))).expect("rp"),
                    manifest: None,
                    baseline: checkpoint,
                    end_event: None,
                    event_count: 0,
                    duration_ms: 0,
                }),
                assets: vec![img_asset, asset(2)],
                extent: Some(photocraft_engine::party::ImageExtent { width: 1024, height: h }),
            });
        }
    }
    let room = RoomView {
        id: room_id,
        revision: 12,
        epoch: 3,
        phase: Phase::Reveal,
        round: 2,
        mode: Mode::ExquisiteCorpse,
        timer_ms: None,
        moderator: authors[0].id,
        members: authors.iter().cloned().map(|participant| MemberView { participant, connected: true, ready: true }).collect(),
        waiting: vec![],
        paused: None,
        deadline_ms: None,
        assignment: None,
        reveal,
    };
    let mut manifest = GalleryManifest::from_reveal(pid, &room, authors[0].id, "2026-12-17T12:00:00Z".into()).expect("manifest");
    manifest.title = title.into();
    let total_h = heights.iter().copied().sum::<u32>().max(1);
    let mut rgba = Vec::with_capacity((1024 * total_h * 4) as usize);
    let palette: [[u8; 4]; 3] = [[224, 134, 98, 255], [96, 166, 184, 255], [146, 178, 108, 255]];
    for (idx, &h) in heights.iter().enumerate() {
        let base = palette[idx];
        for y in 0..h {
            let stripe = if (y / 24) % 2 == 0 { 0i16 } else { 18 };
            for x in 0..1024u32 {
                let border = !(12..1012).contains(&x) || y < 6 || y + 6 >= h;
                if border {
                    rgba.extend_from_slice(&[38, 42, 48, 255]);
                } else {
                    rgba.push((i16::from(base[0]) + stripe).clamp(0, 255) as u8);
                    rgba.push((i16::from(base[1]) + stripe).clamp(0, 255) as u8);
                    rgba.push((i16::from(base[2]) + stripe).clamp(0, 255) as u8);
                    rgba.push(255);
                }
            }
        }
    }
    (manifest, room, game, Arc::new(RoomImage { width: 1024, height: total_h, rgba }))
}

#[test]
fn batch5_gallery_enlarged_viewer_popup_guard_inspect_and_workspace_reset() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, false, |app| {
        let _ = populate_gallery_fixture(app);
        app.ui.gallery.section = GallerySection::Completed;
        set_signed_in_profile(app, make_participant(0, "Maya"), true);
    });

    // Enter enlarged viewer via explicit Enlarge button.
    require_rect(&harness.ctx, size, "gallery.preview");
    click_control(&mut harness, size, "gallery.enlarge");
    assert!(harness.state().ui.gallery.enlarged);
    let viewer_rect = require_rect(&harness.ctx, size, "gallery.viewer.preview");
    assert!(viewer_rect.width() > 800.0 && viewer_rect.height() > 500.0, "expected full-window enlarged preview: {viewer_rect:?}");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "gallery.filter").is_none());

    // control::inspect exposes the new enlarged viewer IDs.
    let snap = control::inspect(harness.state(), &harness.ctx);
    let controls = snap["roomControls"].as_object().expect("roomControls map");
    assert!(controls.contains_key("gallery.viewer.back"));
    assert!(controls.contains_key("gallery.viewer.preview"));
    assert!(!controls.contains_key("gallery.enlarge"));

    // Escape does NOT exit enlarged viewer while the Place in Shared Canvas popup is open.
    click_control(&mut harness, size, "gallery.world");
    assert!(egui::Popup::is_any_open(&harness.ctx));
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(harness.state().ui.gallery.enlarged, "Escape while popup open must not exit enlarged viewer");

    // Plain Escape exits enlarged viewer cleanly.
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(!harness.state().ui.gallery.enlarged);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "gallery.viewer.back").is_none());
    require_rect(&harness.ctx, size, "gallery.preview");

    // Re-enter enlarged view, then switch to Home -> clears enlarged mode and forgets viewer rects.
    click_control(&mut harness, size, "gallery.enlarge");
    assert!(harness.state().ui.gallery.enlarged);
    click_control(&mut harness, size, "workspace.home");
    assert!(!harness.state().ui.gallery.open);
    assert!(!harness.state().ui.gallery.enlarged);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "gallery.viewer.preview").is_none());
}

#[test]
fn batch5_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_BATCH5_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create batch5 screenshot dir");

    // 1. Enlarged Animation viewer in Drawing replay mode with side-by-side Frame & Timelapse sliders.
    render_screenshot(
        &out_dir,
        "gallery-enlarged-animation-replay-1280x720.png",
        vec2(1280.0, 720.0),
        |app| {
            let _ = populate_gallery_fixture(app);
            app.ui.gallery.section = GallerySection::Completed;
            app.ui.gallery.enlarged = true;
            app.session.gallery.image = Some(make_procedural_image(768, 512, 3));
            set_signed_in_profile(app, make_participant(0, "Maya"), true);
        },
        |harness| {
            {
                let st = harness.state_mut();
                st.ui.gallery.replay_mode = true;
                st.ui.gallery.frame = 1;
                st.ui.gallery.replay_step = 3;
                st.session.gallery.replay = Some(ReplayInfo {
                    duration_ms: 800,
                    baseline_only: false,
                    missing: false,
                    moments: (0..6)
                        .map(|i| ReplayMoment {
                            revision: i + 1,
                            elapsed_ms: i * 160,
                            command: if i == 0 { "file.new" } else { "paint.stroke" }.into(),
                            kind: if i == 0 { "baseline" } else { "resolved" }.into(),
                        })
                        .collect(),
                });
            }
            harness.run_steps(4);
        },
    );

    // 2. Normal Gallery grid with variable-height Exquisite Corpse selected (hint, Enlarge, part buttons).
    let (manifest_c, _room_c, _game_c, img_c) = make_variable_corpse_fixture(501, "Three-Headed Frog", [256, 512, 1024]);
    let manifest_c = Arc::new(manifest_c);
    {
        let m = Arc::clone(&manifest_c);
        let img = Arc::clone(&img_c);
        render_screenshot(
            &out_dir,
            "gallery-grid-corpse-parts-1280x720.png",
            vec2(1280.0, 720.0),
            move |app| {
                let _ = populate_gallery_fixture(app);
                app.ui.gallery.section = GallerySection::Completed;
                app.session.gallery.active = Some(m);
                app.session.gallery.image = Some(img);
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
            },
            |harness| {
                harness.run_steps(4);
            },
        );
    }

    // 3. Enlarged variable-height Exquisite Corpse full creature at 1600x900.
    {
        let m = Arc::clone(&manifest_c);
        let img = Arc::clone(&img_c);
        render_screenshot(
            &out_dir,
            "gallery-enlarged-corpse-full-1600x900.png",
            vec2(1600.0, 900.0),
            move |app| {
                let _ = populate_gallery_fixture(app);
                app.ui.gallery.section = GallerySection::Completed;
                app.ui.gallery.enlarged = true;
                app.session.gallery.active = Some(m);
                app.session.gallery.image = Some(img);
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
            },
            |harness| {
                harness.run_steps(4);
            },
        );
    }

    // 4. Enlarged variable-height Exquisite Corpse with Head isolated (256 px) & author credit.
    {
        let m = Arc::clone(&manifest_c);
        let img = Arc::clone(&img_c);
        render_screenshot(
            &out_dir,
            "gallery-enlarged-corpse-head-1280x720.png",
            vec2(1280.0, 720.0),
            move |app| {
                let _ = populate_gallery_fixture(app);
                app.ui.gallery.section = GallerySection::Completed;
                app.ui.gallery.enlarged = true;
                app.ui.gallery.corpse_part = Some(0);
                app.session.gallery.active = Some(m);
                app.session.gallery.image = Some(img);
                set_signed_in_profile(app, make_participant(0, "Maya"), true);
            },
            |harness| {
                harness.run_steps(4);
            },
        );
    }

    // 5. Post-game Reveal Animation Drawing Timelapse with side-by-side Frame & Timelapse sliders.
    let tmp_gal = tempfile::tempdir().expect("gal tmp");
    let gal_db = tmp_gal.path().join("drafts.sqlite3");
    let (anim_manifest, _rid, gid) = make_game_manifest(800, "Bouncing Cat Loop", Mode::Animation { rotations: 1 });
    let entry_id = ProjectId::new(gid.as_str()).expect("eid");
    let mut anim_m = anim_manifest.clone();
    anim_m.id = entry_id;
    let anim_m = Arc::new(anim_m);
    let anim_m_after = Arc::clone(&anim_m);
    let anim_img = make_procedural_image(768, 512, 4);
    let anim_img_after = Arc::clone(&anim_img);
    render_screenshot(
        &out_dir,
        "reveal-animation-timelapse-1280x720.png",
        vec2(1280.0, 720.0),
        move |app| {
            let _ = app.session.enable_local_projects(gal_db, Default::default());
            let room = match &anim_manifest.content {
                photocraft_engine::party::gallery::GalleryContent::Game { room } => room.clone(),
                _ => unreachable!(),
            };
            app.session.rooms.status.room = Some(*room);
            app.session.rooms.status.profile = Some(make_participant(0, "Maya"));
            app.session.gallery.items.push(make_gallery_item(800, "Bouncing Cat Loop", "animation", false, false));
            app.session.gallery.items[0].id = entry_id;
            app.session.gallery.active = Some(anim_m);
            app.session.gallery.image = Some(anim_img);
            app.session.gallery.image_revision = 1;
            app.ui.komaphone.home_open = false;
            app.ui.rooms.open = false;
            app.ui.rooms.view_reveal = true;
            app.ui.rooms.announced_reveal = Some(gid);
            app.ui.rooms.restored_reveal = Some(gid);
            app.ui.rooms.reveal_timelapse_active = true;
            app.ui.rooms.animation.frame = 1;
        },
        move |harness| {
            for _ in 0..20 {
                if !harness.state().session.gallery.busy() {
                    break;
                }
                harness.run_steps(1);
                std::thread::sleep(Duration::from_millis(5));
            }
            {
                let st = harness.state_mut();
                st.session.gallery.error = None;
                st.session.gallery.notice = None;
                if st.session.gallery.items.is_empty() {
                    let mut it = make_gallery_item(800, "Bouncing Cat Loop", "animation", false, false);
                    it.id = entry_id;
                    st.session.gallery.items.push(it);
                }
                st.session.gallery.active = Some(anim_m_after);
                st.session.gallery.image = Some(anim_img_after);
                st.session.gallery.image_revision = 2;
                st.session.gallery.replay = Some(ReplayInfo {
                    duration_ms: 500,
                    baseline_only: false,
                    missing: false,
                    moments: (0..5)
                        .map(|i| ReplayMoment { revision: i + 1, elapsed_ms: i * 125, command: "paint.stroke".into(), kind: "resolved".into() })
                        .collect(),
                });
                st.ui.rooms.reveal_timelapse_active = true;
                st.ui.rooms.animation.frame = 1;
            }
            harness.run_steps(2);
            harness.state_mut().session.gallery.error = None;
        },
    );

    // 6. Post-game Reveal Exquisite Corpse with variable-height part (Torso) isolated.
    let (_m_r, room_r, gid_r, _img_r) = make_variable_corpse_fixture(801, "Three-Headed Frog", [256, 512, 1024]);
    let torso_img = make_procedural_image(1024, 512, 1);
    let torso_hash = AssetHash::new(&hex64(101)).expect("torso hash");
    render_screenshot(
        &out_dir,
        "reveal-corpse-part-isolated-1280x720.png",
        vec2(1280.0, 720.0),
        move |app| {
            app.session.rooms.status.room = Some(room_r);
            app.session.rooms.status.profile = Some(make_participant(0, "Maya"));
            app.session.rooms.media.reconcile(&app.session.rooms.status);
            app.session.rooms.media.images.insert(torso_hash, torso_img);
            app.ui.komaphone.home_open = false;
            app.ui.rooms.open = false;
            app.ui.rooms.view_reveal = true;
            app.ui.rooms.announced_reveal = Some(gid_r);
            app.ui.rooms.restored_reveal = Some(gid_r);
            app.ui.rooms.corpse_view.game = Some(gid_r);
            app.ui.rooms.corpse_view.visible_parts = 3;
            app.ui.rooms.corpse_view.isolated_part = Some(1);
        },
        |harness| {
            harness.run_steps(4);
        },
    );
}
