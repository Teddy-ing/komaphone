//! Opt-in offscreen wgpu visual-capture integration test for Komaphone Batch 7 & 8 UI states.
//!
//! Gated behind `KOMAPHONE_BATCH7_8_SCREENSHOT_DIR` (exits immediately when unset).
//! Covers:
//! 1. Local username/password auth UI (`local_password_enabled: true`) — popover & all 3 local tabs.
//! 2. Animation persistent `Background` layer (outside Guide mode) — unlocked & selected/locked.
//! 3. Shared Canvas Trash confirmation & dismissible enriched notice (`SK-D17`, `EW-25`).
//! 4. Resizable floating `Brush Settings` window & disabled `Hardness` for non-round tips (`SK-D13`, `SK-D15`).
//! 5. Active peer-drawing colored layer dot alongside `Opacity (shared)` (`SK-D11 #6A`).

use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use egui::{Event, Modifiers, PointerButton, Pos2, Rect, Shape, Vec2, vec2};
use egui_kittest::kittest::{NodeT, Queryable};
use photocraft_codecs::{ChannelLayout, EncodeOptions, Format, Image};
use photocraft_doc::LayerContent;
use photocraft_engine::Session;
use photocraft_engine::paint::{BrushSettings, TipShape, presets};
use photocraft_engine::party::room::{Assignment, AssignmentView, MemberView, Phase, Reference, RoomView};
use photocraft_engine::party::{
    ANIMATION_HEIGHT, ANIMATION_WIDTH, AssetHash, AssetRef, AssignmentId, DeviceId, GameId, Mode, Participant, ParticipantId, ProjectId, RoomId,
};
use photocraft_engine::rooms::NoteDraft;
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::{CanvasSummary, Member, Peer, Person, PreviewStyle},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::komaphone_account::{self, AuthMode};
use photocraft_ui_egui::komaphone_presets::{self, DockSplits};
use photocraft_ui_egui::komaphone_quick_wheel::record_recent_color;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::layer_row_ui::{self, Indicator};
use photocraft_ui_egui::state::ColorPanelMode;
use photocraft_ui_egui::theme::{ThemeKind, Tokens};
use photocraft_ui_egui::{PhotocraftApp, Services, Tool, control, komaphone_workspace};
use serde_json::json;

type Batch78Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://batch78.example.invalid";
const WORLD_OFFLINE_ENDPOINT: &str = "https://batch78.example.invalid";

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

fn current_unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(1_795_200_000_000, |d| d.as_millis() as u64)
}

/// Instant loopback HTTP responder that returns 503 so `komaphone.account.checkAuthConfig` never
/// contacts a live host or blocks teardown while `session.rooms.available()` remains `true`.
struct OfflineAuthStub {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl OfflineAuthStub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback auth stub");
        let addr = listener.local_addr().expect("stub local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        Self { addr, stop, handle: Some(handle) }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for OfflineAuthStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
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

#[derive(Clone, Copy, Default)]
struct StorageOpts {
    local_projects: bool,
    rooms: bool,
    worlds: bool,
}

fn build_harness(
    size: Vec2,
    theme: ThemeKind,
    storage: StorageOpts,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
) -> (Batch78Harness, Option<tempfile::TempDir>) {
    let needs_tmp = storage.local_projects || storage.rooms || storage.worlds;
    let temp = needs_tmp.then(|| tempfile::tempdir().expect("create tempdir"));
    let drafts_path = storage.local_projects.then(|| temp.as_ref().expect("tempdir").path().join("drafts.sqlite3"));
    let rooms_path = storage.rooms.then(|| temp.as_ref().expect("tempdir").path().join("rooms.sqlite3"));
    let worlds_path = storage.worlds.then(|| temp.as_ref().expect("tempdir").path().join("worlds.sqlite3"));

    let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
    render_options.predictable_texture_filtering = true;
    let mut harness = egui_kittest::Harness::builder()
        .with_size(size)
        .with_pixels_per_point(1.0)
        .with_step_dt(1.0 / 60.0)
        .with_max_steps(64)
        .with_render_options(render_options)
        .wgpu()
        .build_eframe(move |cc| {
            let mut session = Session::new();
            if let Some(path) = rooms_path {
                session.enable_rooms(path, Default::default()).expect("enable rooms");
                drain_initial_room_worker(&mut session);
            }
            if let Some(path) = drafts_path {
                session.enable_local_projects(path, Default::default()).expect("enable local projects");
                session.flush_local_projects(Duration::from_secs(20)).expect("flush initial local projects");
            }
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
            if let Some(rs) = cc.wgpu_render_state.as_ref() {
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

fn pointer_btn(harness: &mut Batch78Harness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut Batch78Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn click_control(harness: &mut Batch78Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.run_steps(4);
}

fn type_into_control(harness: &mut Batch78Harness, size: Vec2, id: &str, text: &str) {
    click_control(harness, size, id);
    harness.event(Event::Text(text.to_owned()));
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

fn render_and_save(harness: &mut Batch78Harness, out_dir: &Path, name: &str, size: Vec2) {
    harness.run_steps(6);
    let img = harness.render().unwrap_or_else(|e| panic!("wgpu offscreen render {name}: {e}"));
    assert_eq!((img.width(), img.height()), (size.x as u32, size.y as u32), "unexpected dimensions for {name}");
    let path = out_dir.join(name);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
    println!("saved {}", path.display());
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
    ]
}

fn setup_local_auth_home(app: &mut PhotocraftApp, endpoint: &str) {
    app.ui.komaphone.home_open = true;
    app.ui.world.open = false;
    app.ui.rooms.open = false;
    app.ui.rooms.advanced_connection = true;
    app.ui.rooms.endpoint = endpoint.to_owned();
    app.session.rooms.status.paired = false;
    app.session.rooms.status.signed_in = false;
    app.session.rooms.status.hosted = false;
    app.session.rooms.status.profile = None;
    app.session.rooms.status.error = None;
    app.session.rooms.status.notice = None;
    app.session.rooms.auth_config = Some((endpoint.to_owned(), true));
}

fn setup_solo_rich(app: &mut PhotocraftApp) {
    app.run("file.new", json!({ "width": 800, "height": 600, "background": "white" })).expect("file.new");
    app.run("layer.new.layer", json!({ "name": "Sketch" })).expect("sketch layer");
    for stroke in [
        json!({"points": [[140, 420], [280, 260], [430, 210], [600, 290], [690, 430]], "size": 44, "color": [0.22, 0.48, 0.76, 0.88], "seed": 31}),
        json!({"points": [[160, 460], [360, 380], [560, 400], [690, 470]], "size": 36, "color": [0.20, 0.60, 0.44, 0.90], "seed": 32}),
        json!({"points": [[560, 150], [562, 152]], "size": 68, "color": [0.95, 0.76, 0.30, 0.95], "seed": 33}),
        json!({"points": [[210, 430], [310, 295], [430, 240], [550, 305], [630, 430]], "size": 6, "color": [0.14, 0.17, 0.24, 1.0], "seed": 34}),
    ] {
        let _ = app.session.execute("paint.stroke", stroke);
    }
    set_signed_in_maya(app);
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.tool = Tool::Brush;
    app.ui.color_panel.mode = ColorPanelMode::ColorWheel;
    for rgb in sample_palette().into_iter().rev() {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.run("tools.setColors", json!({ "foreground": [0.18, 0.48, 0.82, 1.0], "background": [0.95, 0.76, 0.28, 1.0] })).expect("colors");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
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

fn setup_world(app: &mut PhotocraftApp, tab: WorldDockTab, with_sqlite: bool, with_drawing_peers: bool) {
    let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2000)).expect("dev");
    let cid = CanvasId::new(&hex32(0xA001)).expect("cid");
    if with_sqlite {
        app.session.world_open(cid).expect("world_open sqlite");
    }
    let mut world = WorldState::new(cid, owner, "Weekend Mural".into()).expect("world");
    let mut op = 1u128;
    for (idx, (name, opacity, locked)) in [
        ("Background Wash", 0.95_f32, true),
        ("Sky & Clouds", 0.85, false),
        ("Midground Hills", 1.0, false),
        ("Architecture", 1.0, false),
        ("Characters", 1.0, false),
        ("Ink Lineart", 1.0, false),
        ("Highlights", 0.72, false),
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
    let alex = OwnerId::new(&hex32(0x1100)).expect("alex");
    let alex_dev = WorldDeviceId::new(&hex32(0x2100)).expect("alex_dev");
    let sam = OwnerId::new(&hex32(0x1200)).expect("sam");
    let sam_dev = WorldDeviceId::new(&hex32(0x2200)).expect("sam_dev");
    let home = coordinates::home(cid);
    let mut peers = vec![Peer {
        profile: alex,
        device: alex_dev,
        camera: home.clone(),
        preview: if with_drawing_peers { vec![[-120.0, -35.0], [-40.0, -120.0], [45.0, -55.0]] } else { vec![] },
        cursor: with_drawing_peers.then(|| coordinates::point(&home.region, [45.0, -55.0]).expect("alex cursor")),
        stroke: with_drawing_peers.then(|| PreviewStyle {
            id: StrokeId::new(&"aa".repeat(16)).expect("alex sid"),
            anchor: home.region,
            width: 10.0,
            color: Srgba { rgba: [0.94, 0.42, 0.22, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 5,
            preserve_alpha: false,
        }),
        expires_at_ms: u64::MAX,
        active_layer: 0,
    }];
    if with_drawing_peers {
        peers.push(Peer {
            profile: sam,
            device: sam_dev,
            camera: home.clone(),
            preview: vec![[70.0, 20.0], [115.0, 65.0], [155.0, 25.0]],
            cursor: Some(coordinates::point(&home.region, [155.0, 25.0]).expect("sam cursor")),
            stroke: Some(PreviewStyle {
                id: StrokeId::new(&"bb".repeat(16)).expect("sam sid"),
                anchor: home.region,
                width: 12.0,
                color: Srgba { rgba: [0.22, 0.66, 0.92, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                layer: 6,
                preserve_alpha: false,
            }),
            expires_at_ms: u64::MAX,
            active_layer: 0,
        });
    }
    let world_arc = Arc::new(world);
    app.session.worlds.account = Some(Account { endpoint: WORLD_OFFLINE_ENDPOINT.into(), profile: owner, device: dev });
    app.session.worlds.items = vec![summary.clone()];
    app.session.worlds.people = vec![
        Person { profile: owner, display_name: "Maya".into() },
        Person { profile: alex, display_name: "Alex".into() },
        Person { profile: sam, display_name: "Sam".into() },
    ];
    app.session.worlds.members = vec![Member { profile: owner, owner: true }, Member { profile: alex, owner: false }, Member { profile: sam, owner: false }];
    app.session.worlds.peers = peers;
    app.session.worlds.active = Some(Canvas {
        info: summary,
        canonical: Arc::clone(&world_arc),
        display: world_arc,
        pending: 0,
        viewer: Viewer {
            camera: home,
            bookmarks: vec![Bookmark { name: "Main Arch".into(), camera: coordinates::home(cid) }],
            review: None,
            active_layer: 5,
            hidden_layers: 0b0000_0001,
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
    for rgb in sample_palette().into_iter().rev() {
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
    app.run("tools.setColors", json!({ "foreground": [0.86, 0.34, 0.24, 1.0], "background": [0.95, 0.92, 0.84, 1.0] })).expect("colors");
    let _ = komaphone_presets::select_preset(app, "Hard Round", false);
}

fn settle_world(harness: &mut Batch78Harness) {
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
    for _ in 0..20 {
        harness.step();
        harness.state_mut().ui.world.message = None;
        harness.state_mut().session.worlds.error = None;
    }
}

/// Minimal FIPS 180-4 SHA-256 so test-generated animation PNG assets pass `RoomMedia::accept`
/// without adding a dev-dependency to `photocraft-ui-egui`.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(out, "{word:08x}");
    }
    out
}

fn asset_from_png(bytes: &[u8]) -> AssetRef {
    AssetRef { hash: AssetHash::new(&sha256_hex(bytes)).expect("asset hash"), bytes: bytes.len() as u64 }
}

fn make_twilight_background_png() -> (Vec<u8>, Arc<RoomImage>) {
    let w = ANIMATION_WIDTH;
    let h = ANIMATION_HEIGHT;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        let sky_r = (36.0 + fy * 148.0).min(242.0);
        let sky_g = (48.0 + fy * 92.0).min(176.0);
        let sky_b = (96.0 + (1.0 - fy) * 58.0).min(178.0);
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let (mut r, mut g, mut b) = (sky_r as u8, sky_g as u8, sky_b as u8);
            let mdx = (fx - 0.72) * 1.5;
            let mdy = fy - 0.24;
            let md = (mdx * mdx + mdy * mdy).sqrt();
            if md < 0.085 {
                r = 250;
                g = 242;
                b = 214;
            } else if md < 0.145 {
                let glow = 1.0 - (md - 0.085) / 0.06;
                r = (f32::from(r) + glow * 52.0).min(255.0) as u8;
                g = (f32::from(g) + glow * 44.0).min(255.0) as u8;
                b = (f32::from(b) + glow * 26.0).min(255.0) as u8;
            }
            let far_hill = 0.60 + 0.06 * (fx * 5.2 + 0.4).sin() + 0.025 * (fx * 11.0).cos();
            let near_hill = 0.74 + 0.05 * (fx * 4.0 + 2.1).sin() + 0.02 * (fx * 9.0).cos();
            if fy > near_hill {
                (r, g, b) = (28, 44, 58);
            } else if fy > far_hill {
                (r, g, b) = (58, 72, 104);
            }
            let i = ((y * w + x) * 4) as usize;
            rgba[i] = r;
            rgba[i + 1] = g;
            rgba[i + 2] = b;
            rgba[i + 3] = 255;
        }
    }
    let img = Image::from_u8(w, h, ChannelLayout::Rgba, rgba.clone()).expect("bg image");
    let png = photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).expect("encode bg png");
    (png, Arc::new(RoomImage { width: w, height: h, rgba }))
}

fn make_solid_png(color: [u8; 4]) -> Vec<u8> {
    let w = ANIMATION_WIDTH;
    let h = ANIMATION_HEIGHT;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for px in rgba.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&color);
    }
    let img = Image::from_u8(w, h, ChannelLayout::Rgba, rgba).expect("solid image");
    photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).expect("encode solid png")
}

fn setup_animation_with_inherited_bg(app: &mut PhotocraftApp, bg_png: &[u8], fg_png: &[u8], comp_png: &[u8], bg_ref: AssetRef, bg_img: Arc<RoomImage>) {
    let maya = Participant { id: ParticipantId::new(&hex32(1)).expect("maya"), device: DeviceId::new(&hex32(11)).expect("mdev"), display_name: "Maya".into() };
    let alex = Participant { id: ParticipantId::new(&hex32(2)).expect("alex"), device: DeviceId::new(&hex32(12)).expect("adev"), display_name: "Alex".into() };
    let room_id = RoomId::new(&hex32(0x7100)).expect("room");
    let game_id = GameId::new(&hex32(0x8100)).expect("game");
    let project = ProjectId::new(&hex32(0x9100)).expect("project");
    let assignment = Assignment { id: AssignmentId { game: game_id, chain: 1, round: 1 }, player: maya.id, project };
    let fg_ref = asset_from_png(fg_png);
    let comp_ref = asset_from_png(comp_png);
    set_signed_in_maya(app);
    app.session.rooms.status.note_draft = Some(NoteDraft { assignment: assignment.id, note: String::new() });
    app.session.rooms.status.room = Some(RoomView {
        id: room_id,
        revision: 4,
        epoch: 1,
        phase: Phase::Drawing,
        round: 1,
        mode: Mode::Animation { rotations: 2 },
        timer_ms: Some(180_000),
        moderator: maya.id,
        members: vec![MemberView { participant: maya, connected: true, ready: true }, MemberView { participant: alex, connected: true, ready: true }],
        waiting: vec![],
        paused: None,
        deadline_ms: Some(current_unix_ms().saturating_add(138_000)),
        assignment: Some(AssignmentView {
            assignment: assignment.clone(),
            submitted: false,
            reference: Some(Reference::Animation {
                image: comp_ref,
                note: "Drift the glowing lantern gently toward the moon.".into(),
                guide: None,
                foreground: Some(fg_ref),
            }),
            background: Some(bg_ref),
        }),
        reveal: vec![],
    });
    let status = app.session.rooms.status.clone();
    app.session.rooms.media.accept(&status, room_id, bg_ref, Arc::new(bg_png.to_vec())).expect("accept bg");
    app.session.rooms.media.accept(&status, room_id, comp_ref, Arc::new(comp_png.to_vec())).expect("accept comp");
    app.session.rooms.media.accept(&status, room_id, fg_ref, Arc::new(fg_png.to_vec())).expect("accept fg");
    app.session.rooms.media.images.insert(comp_ref.hash, bg_img);
    app.ui.rooms.auto_opened_assignment = Some(assignment.id);
    app.ui.rooms.round_cue = None;
    app.ui.rooms.open = false;
    app.ui.rooms.ref_drawer_open = false;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.session.open_room_draft().expect("open animation draft");
    app.session.flush_local_projects(Duration::from_secs(20)).expect("flush animation draft");
    // Paint a glowing lantern onto Layer 1 (active above the inherited Background layer).
    let _ = app.session.execute("paint.stroke", json!({"points": [[560, 440], [562, 442]], "size": 190, "color": [1.0, 0.78, 0.28, 0.42], "seed": 41}));
    let _ = app.session.execute("paint.stroke", json!({"points": [[560, 440], [562, 442]], "size": 92, "color": [0.99, 0.62, 0.20, 0.96], "seed": 42}));
    let _ = app.session.execute("paint.stroke", json!({"points": [[560, 492], [560, 560]], "size": 8, "color": [0.98, 0.88, 0.56, 0.95], "seed": 43}));
}

fn expand_canvas_options_and_scroll(harness: &mut Batch78Harness, size: Vec2) {
    click_control(harness, size, "world.section.canvas");
    // Scroll the right dock downward so `Move canvas to Trash` and `Komaphone v...` both stay inside the viewport.
    let scroll_pos = Pos2::new(size.x - 140.0, size.y * 0.6);
    harness.event(Event::PointerMoved(scroll_pos));
    for _ in 0..8 {
        harness.event(Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, -180.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
        });
        harness.run_steps(2);
    }
    harness.run_steps(4);
}

#[inline(never)]
fn save_shot(
    out_dir: &Path,
    name: &str,
    size: Vec2,
    theme: ThemeKind,
    storage: StorageOpts,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
    after: impl FnOnce(&mut Batch78Harness),
) {
    let (mut h, _tmp) = build_harness(size, theme, storage, configure);
    after(&mut h);
    render_and_save(&mut h, out_dir, name, size);
}

#[inline(never)]
fn capture_local_auth(out_dir: &Path, size: Vec2) {
    let auth_stub = OfflineAuthStub::start();
    let auth_ep = auth_stub.endpoint();
    let rooms = StorageOpts { rooms: true, ..Default::default() };

    let ep = auth_ep.clone();
    save_shot(
        out_dir,
        "01-account-popover-local-enabled-1280x720.png",
        size,
        ThemeKind::Pro,
        rooms,
        move |app| setup_local_auth_home(app, &ep),
        |h| {
            click_control(h, size, "account.pill");
            require_rect(&h.ctx, size, "account.popover.signIn");
            require_rect(&h.ctx, size, "account.popover.localSignIn");
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(texts.iter().any(|t| t == "Sign in with Google"), "popover missing Google button: {texts:?}");
            assert!(texts.iter().any(|t| t == "Sign in with username"), "popover missing username button: {texts:?}");
        },
    );

    let ep = auth_ep.clone();
    save_shot(
        out_dir,
        "02-account-modal-username-dark-1280x720.png",
        size,
        ThemeKind::Pro,
        rooms,
        move |app| {
            setup_local_auth_home(app, &ep);
            komaphone_account::open_sign_in_gate(app, None, None);
            app.ui.account.mode = AuthMode::LocalSignIn;
        },
        |h| {
            for id in [
                "account.mode.google",
                "account.mode.localSignIn",
                "account.mode.localRegister",
                "account.mode.localReset",
                "account.local.username",
                "account.local.password",
                "komaphone.account.localSignIn",
            ] {
                require_rect(&h.ctx, size, id);
            }
            let dummy_pw = "sample-passphrase-12";
            type_into_control(h, size, "account.local.username", "maya_art");
            type_into_control(h, size, "account.local.password", dummy_pw);
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(!texts.iter().any(|t| t.contains(dummy_pw)), "password text leaked unmasked");
        },
    );

    let ep = auth_ep.clone();
    save_shot(
        out_dir,
        "03-account-modal-register-light-1280x720.png",
        size,
        ThemeKind::ProLight,
        rooms,
        move |app| {
            setup_local_auth_home(app, &ep);
            app.ui.rooms.display_name = "Maya".into();
            komaphone_account::open_sign_in_gate(app, None, None);
            app.ui.account.mode = AuthMode::LocalRegister;
        },
        |h| {
            for id in [
                "account.local.username",
                "account.local.password",
                "account.local.confirmPassword",
                "account.local.admission",
                "komaphone.account.localRegister",
            ] {
                require_rect(&h.ctx, size, id);
            }
            let dummy_invite = "sample-invite-code";
            type_into_control(h, size, "account.local.admission", dummy_invite);
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(!texts.iter().any(|t| t.contains(dummy_invite)), "invite code leaked unmasked");
        },
    );

    save_shot(
        out_dir,
        "04-account-modal-reset-dark-1280x720.png",
        size,
        ThemeKind::Pro,
        rooms,
        move |app| {
            setup_local_auth_home(app, &auth_ep);
            komaphone_account::open_sign_in_gate(app, None, None);
            app.ui.account.mode = AuthMode::LocalReset;
        },
        |h| {
            for id in [
                "account.local.username",
                "account.local.resetToken",
                "account.local.password",
                "account.local.confirmPassword",
                "komaphone.account.localResetPassword",
            ] {
                require_rect(&h.ctx, size, id);
            }
            let dummy_reset = "sample-reset-code";
            type_into_control(h, size, "account.local.username", "maya_art");
            type_into_control(h, size, "account.local.resetToken", dummy_reset);
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(!texts.iter().any(|t| t.contains(dummy_reset)), "reset code leaked unmasked");
        },
    );
    drop(auth_stub);
}

#[inline(never)]
fn capture_animation_background(out_dir: &Path, size: Vec2) {
    let (bg_png, bg_img) = make_twilight_background_png();
    let fg_png = make_solid_png([0, 0, 0, 0]);
    let bg_ref = asset_from_png(&bg_png);
    let bg_bytes = Arc::new(bg_png);
    let fg_bytes = Arc::new(fg_png);

    let (mut h, _tmp) = build_harness(size, ThemeKind::ProMedium, StorageOpts { local_projects: true, rooms: true, worlds: false }, move |app| {
        setup_animation_with_inherited_bg(app, &bg_bytes, &fg_bytes, &bg_bytes, bg_ref, bg_img);
    });
    assert!(!h.state().session.animation_guide_editing(), "05 must be outside Guide mode");
    let (bg_id, l1_id) = {
        let doc_state = h.state().session.active().expect("active animation doc");
        assert_eq!(doc_state.doc.layers.len(), 2, "expected [Background, Layer 1]");
        let bg = doc_state.doc.layers[0].id;
        let l1 = doc_state.doc.layers[1].id;
        assert_eq!(doc_state.active_layer, Some(l1), "Layer 1 must be active");
        assert!(h.state().session.is_pinned_animation_background(bg));
        assert!(!doc_state.doc.layer(bg).expect("bg").locks.all, "Background should start unlocked");
        let LayerContent::Raster(surf) = &doc_state.doc.layer(bg).expect("bg").content else { panic!("raster bg") };
        assert!(surf.pixel(10, 10)[0] < 0.35, "inherited twilight sky must not be blank white");
        (bg, l1)
    };
    // First capture unmodified default `DockSplits` at 1280x720 (documents the tight Layers viewport with the Guide row).
    render_and_save(&mut h, out_dir, "05b-animation-bg-layer-default-split-1280x720.png", size);

    // Widen the Layers dock split (equivalent to dragging the splitters) so both Layer 1 and Background
    // rows — including the `lock-open` icon — are completely visible and unclipped at once.
    h.state_mut().ui.komaphone.dock.splits = DockSplits { color: 0.22, layers: 0.48 };
    h.run_steps(6);
    let rows = layer_row_ui::recorded(&h.ctx);
    assert!(rows.iter().any(|r| r.layer == l1_id.0), "Layer 1 row must be visible");
    let bg_row = rows.iter().find(|r| r.layer == bg_id.0).expect("Background row must be visible").clone();
    let lock_rect = bg_row.indicators.iter().find_map(|(k, r)| (*k == Indicator::Lock).then_some(*r)).expect("lock indicator on Background row");
    assert!(Rect::from_min_size(Pos2::ZERO, size).contains_rect(bg_row.row), "Background row clipped: {:?}", bg_row.row);
    render_and_save(&mut h, out_dir, "05-animation-bg-layer-unlocked-1280x720.png", size);

    // Lock Background via its row lock toggle and select it -> footer Delete layer is disabled.
    click_pos(&mut h, lock_rect.center());
    h.run_steps(4);
    {
        let doc = &h.state().session.active().expect("active").doc;
        assert!(doc.is_background(bg_id), "Background must stay pinned after lock toggle");
        assert!(doc.layer(bg_id).expect("bg").locks.all, "Background lock must be engaged");
    }
    h.state_mut().run("layer.select", json!({ "layer": bg_id.0 })).expect("select Background");
    h.run_steps(6);
    assert_eq!(h.state().session.active().expect("active").active_layer, Some(bg_id));
    let delete_btn = h.get_by_label("Delete layer");
    assert!(delete_btn.accesskit_node().is_disabled(), "Delete layer must be disabled when Background is selected");
    render_and_save(&mut h, out_dir, "06-animation-bg-layer-selected-1280x720.png", size);
}

#[inline(never)]
fn capture_world_trash(out_dir: &Path, size: Vec2) {
    let worlds = StorageOpts { worlds: true, ..Default::default() };

    save_shot(
        out_dir,
        "07-world-canvas-options-trash-1280x720.png",
        size,
        ThemeKind::Pro,
        worlds,
        |app| setup_world(app, WorldDockTab::World, true, false),
        |h| {
            settle_world(h);
            expand_canvas_options_and_scroll(h, size);
            require_rect(&h.ctx, size, "komaphone.world.delete");
            let texts = collect_shape_texts(&h.output().shapes);
            let ver = format!("Komaphone v{}", env!("CARGO_PKG_VERSION"));
            assert!(texts.iter().any(|t| t == "Move canvas to Trash"), "missing Move canvas to Trash button");
            assert!(texts.iter().any(|t| t == &ver), "missing version footer `{ver}`");
        },
    );

    save_shot(
        out_dir,
        "08-world-trash-confirm-modal-1280x720.png",
        size,
        ThemeKind::ProLight,
        worlds,
        |app| setup_world(app, WorldDockTab::World, true, false),
        |h| {
            settle_world(h);
            expand_canvas_options_and_scroll(h, size);
            click_control(h, size, "komaphone.world.delete");
            require_rect(&h.ctx, size, "world.trashConfirm.confirm");
            require_rect(&h.ctx, size, "world.trashConfirm.cancel");
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(texts.iter().any(|t| t.contains("Weekend Mural")), "trash confirm modal missing canvas name");
        },
    );

    save_shot(
        out_dir,
        "09-world-trash-notice-1280x720.png",
        size,
        ThemeKind::ProMedium,
        worlds,
        |app| setup_world(app, WorldDockTab::World, true, false),
        |h| {
            settle_world(h);
            expand_canvas_options_and_scroll(h, size);
            click_control(h, size, "komaphone.world.delete");
            click_control(h, size, "world.trashConfirm.confirm");
            {
                let st = h.state_mut();
                st.ui.world.message = None;
                st.session.worlds.error = None;
                st.session.worlds.active = None;
                st.session.worlds.items.clear();
                st.session.worlds.notice = Some("Canvas moved to Trash. Its owner can restore the artwork and previous member list.".into());
            }
            h.run_steps(6);
            let enriched = h.state().session.worlds.notice.as_deref().unwrap_or_default().to_owned();
            assert!(enriched.starts_with("\"Weekend Mural\" moved to Trash."), "notice not enriched: {enriched}");
            require_rect(&h.ctx, size, "world.notice.dismiss");
        },
    );
}

#[inline(never)]
fn capture_brush_and_peers(out_dir: &Path, size: Vec2) {
    save_shot(
        out_dir,
        "09-brush-settings-resized-1280x720.png",
        size,
        ThemeKind::Pro,
        StorageOpts::default(),
        |app| {
            setup_solo_rich(app);
            app.run("tools.setBrush", json!({ "brush": { "size": 36.0, "hardness": 0.78 } })).expect("set brush");
            app.ui.panels.brush_settings = true;
            app.ui.brush_settings_size = Some([740.0, 540.0]);
        },
        |h| {
            let win_rect = h.ctx.memory(|m| m.area_rect(egui::Id::unique("brush-settings"))).expect("Brush Settings window rect");
            assert!(win_rect.width() >= 720.0 && win_rect.height() >= 520.0, "Brush Settings did not resize: {win_rect:?}");
        },
    );

    save_shot(
        out_dir,
        "10-brush-picker-disabled-hardness-1280x720.png",
        size,
        ThemeKind::Pro,
        StorageOpts::default(),
        |app| setup_world(app, WorldDockTab::Draw, false, false),
        |h| {
            settle_world(h);
            let hard_round_rect = require_rect(&h.ctx, size, "world.hardness");
            {
                let st = h.state_mut();
                let _ = komaphone_presets::select_preset(st, "Chalk", false);
                assert!(!matches!(st.session.tools.brush.tip, TipShape::Round), "Chalk preset must be non-round");
            }
            h.run_steps(4);
            let hard_chalk_rect = require_rect(&h.ctx, size, "world.hardness");
            assert!((hard_round_rect.width() - hard_chalk_rect.width()).abs() < 1.0, "HUD Hard slot width shifted for non-round preset");
            click_control(h, size, "world.brush.preset");
            assert!(h.state().ui.brush_picker.is_some(), "Brush picker popover must be open");
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(texts.iter().any(|t| t == "Hardness"), "Brush picker popover missing disabled Hardness slider label");
        },
    );

    save_shot(
        out_dir,
        "11-world-peer-drawing-layer-dot-1280x720.png",
        size,
        ThemeKind::ProMedium,
        StorageOpts::default(),
        |app| setup_world(app, WorldDockTab::Draw, false, true),
        |h| {
            settle_world(h);
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(texts.iter().any(|t| t == "Opacity (shared)"), "Layers pane missing Opacity (shared)");
        },
    );

    // Light-theme companion so peer avatar hue vs dark/medium-theme `peer_dot_color` fallback is directly inspectable.
    save_shot(
        out_dir,
        "11b-world-peer-drawing-layer-dot-light-1280x720.png",
        size,
        ThemeKind::ProLight,
        StorageOpts::default(),
        |app| setup_world(app, WorldDockTab::Draw, false, true),
        |h| {
            settle_world(h);
            let texts = collect_shape_texts(&h.output().shapes);
            assert!(texts.iter().any(|t| t == "Opacity (shared)"), "Layers pane missing Opacity (shared)");
        },
    );
}

#[test]
fn komaphone_batch7_8_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_BATCH7_8_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create batch7_8 screenshot dir");
    let size = vec2(1280.0, 720.0);

    capture_local_auth(&out_dir, size);
    capture_animation_background(&out_dir, size);
    capture_world_trash(&out_dir, size);
    capture_brush_and_peers(&out_dir, size);
}
