//! Wave 2 headless UI integration regression tests covering the full-window Party Lobby,
//! signed-out `komaphone://room/...` deep-link continuity & `HIC-09` redaction, auto-open round
//! lifecycle & unsaved-solo guard, `44 px` Party Banner, collapsible `210 pt` reference/note
//! drawer, honest `R1`/`L2` single-click submit, live Waiting Overlay, and full-window Party
//! Reveal Stage (Exquisite Corpse & Animation), plus opt-in offscreen PNG screenshot capture.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, PointerButton, Pos2, Rect, Shape, TextureId, Vec2, vec2};
use photocraft_engine::Session;
use photocraft_engine::gallery::GalleryItem;
use photocraft_engine::party::gallery::GalleryManifest;
use photocraft_engine::party::room::{Assignment, AssignmentView, MemberView, PauseReason, Phase, Reference, RevealedEntry, RoomView};
use photocraft_engine::party::{
    AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, DeviceId, GameId, ImageExtent, Mode, Participant, ParticipantId, ProjectId, ReplayId,
    ReplayRef, RequestId, RoomId,
};
use photocraft_engine::rooms::corpse::{BAND_HEIGHT, SEAM_HEIGHT, WIDTH as CORPSE_WIDTH};
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::rooms::{NoteDraft, RevealPosition};
use photocraft_ui_egui::komaphone_account::PostSignInTarget;
use photocraft_ui_egui::komaphone_corpse::CorpseHeightDrag;
use photocraft_ui_egui::theme::ThemeKind;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool, file_open, komaphone_game_view, komaphone_rooms, komaphone_workspace};
use serde_json::json;

type Wave2Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://komaphone.tedsoftware.org";
const WINDOWS_CAPTION_WIDTH: f32 = 138.0;
const PARTY_BANNER_HEIGHT: f32 = 44.0;
const UNAVAILABLE_GALLERY_NOTICE: &str = "Saving and timelapse replay require local gallery storage.";

const LOBBY_FORBIDDEN_CHROME: &[&str] = &[
    "tool.Brush",
    "tool.Eraser",
    "layers.menu",
    "workspace.zoom",
    "workspace.dimensions",
    "edit.undo",
    "edit.redo",
    "workspace.workroom",
    "workspace.room",
    "home.new",
    "home.gallery",
    "home.room",
    "home.worlds",
];

const REVEAL_FORBIDDEN_CHROME: &[&str] = &[
    "tool.Brush",
    "tool.Eraser",
    "layers.menu",
    "workspace.zoom",
    "workspace.dimensions",
    "edit.undo",
    "edit.redo",
    "workspace.workroom",
    "workspace.room",
    "home.new",
    "party.backToRoom",
    "komaphone.room.submit",
];

fn offline_update_stub() -> photocraft_engine::updates_cmds::CheckFn {
    Box::new(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(Ok(None));
        Ok(rx)
    })
}

/// Pause `photocraft-room-client`'s background worker via `komaphone.room.disconnect` and drain
/// its resulting `Status` event so periodic network ticks never overwrite synthetic fixtures,
/// while keeping `session.rooms.available() == true` for real command enablement checks.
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
) -> (Wave2Harness, Option<tempfile::TempDir>) {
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
        // Match real desktop Komaphone launch defaults (apps/photocraft/src/main.rs).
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

fn press(harness: &mut Wave2Harness, pos: Pos2, pressed: bool) {
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() });
    harness.step();
}

fn click_control(harness: &mut Wave2Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = komaphone_workspace::control_rect(&harness.ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    assert!(viewport_rect(size).contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    let pos = rect.center();
    press(harness, pos, true);
    press(harness, pos, false);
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

fn assert_no_pairwise_overlap(ctx: &egui::Context, size: Vec2, ids: &[&str]) {
    let rects: Vec<(&str, Rect)> = ids.iter().map(|&id| (id, require_rect(ctx, size, id))).collect();
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            let (a_id, a) = rects[i];
            let (b_id, b) = rects[j];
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
            Shape::Text(text) => {
                let rect = text.visual_bounding_rect().intersect(clip);
                out.push((text.galley.text().to_owned(), rect));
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

fn collect_textured_quads(shapes: &[egui::epaint::ClippedShape], clip_only_large: bool) -> Vec<(TextureId, Rect)> {
    fn visit(shape: &Shape, out: &mut Vec<(TextureId, Rect)>, clip_only_large: bool) {
        match shape {
            Shape::Mesh(mesh) if mesh.texture_id != TextureId::default() => {
                let r = mesh.calc_bounds();
                if !clip_only_large || (r.width() >= 32.0 && r.height() >= 16.0) {
                    out.push((mesh.texture_id, r));
                }
            }
            Shape::Rect(rect) if rect.fill_texture_id() != TextureId::default() => {
                if !clip_only_large || (rect.rect.width() >= 32.0 && rect.rect.height() >= 16.0) {
                    out.push((rect.fill_texture_id(), rect.rect));
                }
            }
            Shape::Vec(list) => {
                for item in list {
                    visit(item, out, clip_only_large);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in shapes {
        visit(&clipped.shape, &mut out, clip_only_large);
    }
    out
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

fn make_assignment(game: GameId, chain: u8, round: u8, player: ParticipantId, seed: u16) -> Assignment {
    Assignment { id: AssignmentId { game, chain, round }, player, project: ProjectId::new(&format!("{seed:032x}")).expect("project id") }
}

fn make_asset(seed: u16, bytes: u64) -> AssetRef {
    AssetRef { hash: AssetHash::new(&format!("{seed:064x}")).expect("asset hash"), bytes }
}

fn make_artwork_entry(assignment: Assignment, image: AssetRef, width: u32, height: u32) -> RevealedEntry {
    let ckpt = CheckpointRef { id: CheckpointId::new(assignment.project.as_str()).expect("checkpoint id"), asset: image };
    RevealedEntry::Artwork {
        replay: Box::new(ReplayRef {
            id: ReplayId::new(assignment.project.as_str()).expect("replay id"),
            manifest: None,
            baseline: ckpt,
            end_event: None,
            event_count: 0,
            duration_ms: 0,
        }),
        assignment,
        revision: 1,
        image,
        checkpoint: ckpt,
        assets: vec![image],
        extent: Some(ImageExtent { width, height }),
    }
}

fn make_room(id_char: &str, mode: Mode, phase: Phase, round: u8, members: Vec<MemberView>, assignment: Option<AssignmentView>) -> RoomView {
    let moderator = members.first().expect("at least one member").participant.id;
    RoomView {
        id: RoomId::new(&id_char.repeat(32)).expect("room id"),
        revision: 12,
        epoch: u64::from(round) + 1,
        phase,
        round,
        mode,
        timer_ms: Some(300_000),
        moderator,
        members,
        waiting: vec![],
        paused: None,
        deadline_ms: None,
        assignment,
        reveal: vec![],
    }
}

fn paint_corpse_head(fx: f32, fy: f32, rgb: &mut (u8, u8, u8)) {
    let hd = ((fx - 0.50) / 0.165).powi(2) + ((fy - 0.185) / 0.105).powi(2);
    if hd < 1.0 {
        *rgb = if hd > 0.87 { (38, 42, 54) } else { (118, 92, 74) };
        if ((fx - 0.50) / 0.12).powi(2) + ((fy - 0.195) / 0.072).powi(2) < 1.0 {
            *rgb = (240, 228, 206);
        }
        for ex in [0.445_f32, 0.555_f32] {
            let ed = ((fx - ex) / 0.032).powi(2) + ((fy - 0.185) / 0.022).powi(2);
            if ed < 1.0 {
                *rgb = if ed < 0.28 {
                    (28, 32, 42)
                } else if ed < 0.78 {
                    (236, 178, 56)
                } else {
                    (40, 38, 44)
                };
            }
        }
        if (0.205..0.242).contains(&fy) && (fx - 0.50).abs() < (0.242 - fy) * 0.65 {
            *rgb = (218, 128, 48);
        }
    }
    for side in [-1.0_f32, 1.0_f32] {
        if (0.065..0.125).contains(&fy) && (fx - (0.50 + side * (0.095 + (0.125 - fy) * 0.55))).abs() < (fy - 0.065) * 0.55 {
            *rgb = (78, 60, 50);
        }
    }
    let rd = ((fx - 0.50) / 0.235).powi(2) + ((fy - 0.175) / 0.132).powi(2);
    if (0.89..1.0).contains(&rd) {
        *rgb = (76, 148, 212);
    }
}

fn paint_corpse_torso_and_legs(fx: f32, fy: f32, y: u32, rgb: &mut (u8, u8, u8)) {
    if (0.375..0.645).contains(&fy) && (fx - 0.50).abs() < 0.145 {
        let border = (fx - 0.50).abs() > 0.135 || fy < 0.383 || fy > 0.637;
        *rgb = if border { (52, 44, 34) } else { (194, 150, 78) };
        let gd = ((fx - 0.50) / 0.068).powi(2) + ((fy - 0.505) / 0.048).powi(2);
        if gd < 1.0 {
            *rgb = if gd > 0.78 {
                (64, 52, 36)
            } else if gd > 0.25 {
                (56, 168, 142)
            } else {
                (242, 232, 198)
            };
        }
    }
    if (0.43..0.48).contains(&fy) && ((0.20..0.355).contains(&fx) || (0.645..0.80).contains(&fx)) {
        *rgb = (88, 98, 114);
    }
    for lx in [0.435_f32, 0.565_f32] {
        if (0.645..0.90).contains(&fy) && (fx - lx).abs() < 0.046 {
            let edge = 0.046 - (fx - lx).abs();
            *rgb = if edge < 0.008 {
                (36, 40, 50)
            } else if fy > 0.78 {
                (196, 74, 62)
            } else if (y / 28).is_multiple_of(2) {
                (64, 118, 178)
            } else {
                (232, 224, 208)
            };
        }
    }
    if ((fx - 0.50) / 0.24).powi(2) + ((fy - 0.915) / 0.022).powi(2) < 1.0 && fy > 0.895 {
        *rgb = (176, 172, 164);
    }
}

/// Paint a crisp, seamless 3-band `1024 × 512` Exquisite Corpse creature (Astronaut Owl Head,
/// Brass Clockwork Torso, Striped Rocket Boots) so band seams at `y = 511 -> 0` connect cleanly.
fn make_corpse_bands() -> [Arc<RoomImage>; 3] {
    let w = CORPSE_WIDTH;
    let h = BAND_HEIGHT;
    let total_h = h * 3;
    let mut full = vec![0u8; (w * total_h * 4) as usize];
    for y in 0..total_h {
        let fy = y as f32 / total_h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let mut rgb = if y < h {
                (244u8, 240u8, 232u8)
            } else if y < h * 2 {
                (238u8, 241u8, 238u8)
            } else {
                (242u8, 238u8, 234u8)
            };
            if x % 64 == 0 || y % 64 == 0 {
                rgb = (rgb.0.saturating_sub(10), rgb.1.saturating_sub(10), rgb.2.saturating_sub(10));
            }
            let cloak_half = if fy < 0.28 {
                0.0
            } else if fy < 0.36 {
                0.085 + (fy - 0.28) * 1.1
            } else if fy < 0.72 {
                0.173 + (fy - 0.36) * 0.28
            } else {
                0.0
            };
            if cloak_half > 0.0 && (fx - 0.50).abs() < cloak_half {
                rgb = if cloak_half - (fx - 0.50).abs() < 0.010 { (36, 44, 58) } else { (62, 102, 148) };
            }
            if (0.27..0.39).contains(&fy) && (fx - 0.50).abs() < 0.075 {
                rgb = if 0.075 - (fx - 0.50).abs() < 0.009 { (38, 36, 42) } else { (214, 152, 82) };
            }
            paint_corpse_head(fx, fy, &mut rgb);
            paint_corpse_torso_and_legs(fx, fy, y, &mut rgb);
            let idx = ((y * w + x) * 4) as usize;
            full[idx] = rgb.0;
            full[idx + 1] = rgb.1;
            full[idx + 2] = rgb.2;
            full[idx + 3] = 255;
        }
    }
    let slice = |band: u32| -> Arc<RoomImage> {
        let start = (band * h * w * 4) as usize;
        let end = ((band + 1) * h * w * 4) as usize;
        Arc::new(RoomImage { width: w, height: h, rgba: full[start..end].to_vec() })
    };
    [slice(0), slice(1), slice(2)]
}

fn make_seam_strip_from_head(head: &RoomImage) -> Arc<RoomImage> {
    let start_row = head.height.saturating_sub(SEAM_HEIGHT);
    let start = (start_row * head.width * 4) as usize;
    Arc::new(RoomImage { width: head.width, height: SEAM_HEIGHT, rgba: head.rgba[start..].to_vec() })
}

fn populate_corpse_reveal_room(heights: [u32; 3], bands: Option<&[Arc<RoomImage>; 3]>, app: &mut PhotocraftApp, visible_parts: u8) -> (RoomView, GameId) {
    let maya = make_participant(0, "Maya");
    let alex = make_participant(1, "Alex");
    let sam = make_participant(2, "Sam");
    let members = vec![
        MemberView { participant: maya.clone(), connected: true, ready: true },
        MemberView { participant: alex.clone(), connected: true, ready: true },
        MemberView { participant: sam.clone(), connected: true, ready: true },
    ];
    let game = GameId::new(&"e".repeat(32)).expect("game id");
    let mut room = make_room("c", Mode::ExquisiteCorpse, Phase::Reveal, 2, members.clone(), None);
    let assets = [make_asset(101, 4096), make_asset(102, 4096), make_asset(103, 4096)];
    let mut reveal = Vec::new();
    for chain in 0..3u8 {
        for round in 0..3u8 {
            let player = members[usize::from((chain + round) % 3)].participant.id;
            let assignment = make_assignment(game, chain, round, player, 300 + u16::from(chain) * 16 + u16::from(round));
            reveal.push(make_artwork_entry(assignment, assets[usize::from(round)], CORPSE_WIDTH, heights[usize::from(round)]));
        }
    }
    room.reveal = reveal;
    set_signed_in_profile(app, maya, true);
    app.session.rooms.status.reveal_position = Some(RevealPosition { game, chain: 0, frame: 0, fps: 6, looping: true, visible_parts });
    app.session.rooms.status.room = Some(room.clone());
    app.session.rooms.media.reconcile(&app.session.rooms.status);
    if let Some(imgs) = bands {
        for (asset, img) in assets.iter().zip(imgs.iter()) {
            app.session.rooms.media.images.insert(asset.hash, Arc::clone(img));
        }
    }
    app.ui.rooms.open = false;
    app.ui.rooms.view_reveal = true;
    app.ui.rooms.announced_reveal = Some(game);
    app.ui.rooms.corpse_view.visible_parts = visible_parts;
    (room, game)
}

fn setup_active_corpse_round(
    app: &mut PhotocraftApp,
    members: Vec<MemberView>,
    actor: Participant,
    submitted: bool,
    paused: Option<PauseReason>,
    seam: Option<Arc<RoomImage>>,
) -> Assignment {
    let round = 1u8;
    let game = GameId::new(&"7".repeat(32)).expect("game id");
    let players = members.len().max(1);
    let actor_idx = members.iter().position(|m| m.participant.id == actor.id).unwrap_or(0);
    let chain = ((players + actor_idx - (usize::from(round) % players)) % players) as u8;
    let assignment = make_assignment(game, chain, round, actor.id, 500 + u16::from(round));
    let seam_asset = make_asset(201, 2048);
    let reference =
        if seam.is_some() { Some(Reference::Seam { image: seam_asset, width: CORPSE_WIDTH, height: SEAM_HEIGHT, source_height: None }) } else { None };
    let mut room = make_room(
        "b",
        Mode::ExquisiteCorpse,
        Phase::Drawing,
        round,
        members,
        Some(AssignmentView { assignment: assignment.clone(), submitted: false, reference, background: None }),
    );
    room.paused = paused;
    room.deadline_ms = Some(current_unix_ms().saturating_add(165_000));
    set_signed_in_profile(app, actor, true);
    app.session.rooms.status.room = Some(room);
    app.session.rooms.media.reconcile(&app.session.rooms.status);
    if let Some(img) = seam {
        app.session.rooms.media.images.insert(seam_asset.hash, img);
    }
    app.ui.rooms.auto_opened_assignment = Some(assignment.id);
    app.ui.rooms.round_cue = None;
    app.ui.rooms.open = false;
    app.session.open_room_draft().expect("open room draft");
    app.session.flush_local_projects(Duration::from_secs(20)).expect("flush room draft");
    if submitted {
        app.session.rooms.status.room.as_mut().expect("room").assignment.as_mut().expect("assignment").submitted = true;
    }
    assignment
}

// ========================================================================= 1. Full-Window Party Lobby

#[test]
fn full_window_party_lobby_at_1280_and_1600() {
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        let maya = make_participant(0, "Maya");
        let alex = make_participant(1, "Alex");
        let (mut harness, _tmp) = build_harness(size, false, true, true, {
            let maya = maya.clone();
            move |app| {
                set_signed_in_profile(app, maya, true);
                app.ui.rooms.open = true;
                app.ui.komaphone.home_open = false;
            }
        });

        assert!(komaphone_rooms::is_lobby_active(harness.state()), "lobby must be active at {size:?}");
        assert!(!komaphone_workspace::is_home_active(harness.state()));

        // Zero drawing chrome or Home Hub controls.
        for forbidden in LOBBY_FORBIDDEN_CHROME {
            assert!(komaphone_workspace::control_rect(&harness.ctx, forbidden).is_none(), "chrome `{forbidden}` leaked onto Party Lobby at {size:?}");
        }

        // Create/Join mode cards and all controls fit inside viewport, clear of caption buttons, zero overlap.
        let required = [
            "rooms.home",
            "rooms.workroom",
            "workspace.return",
            "account.pill",
            "rooms.mode.animation",
            "rooms.mode.corpse",
            "komaphone.room.create",
            "rooms.join.link",
            "rooms.join.linkSubmit",
        ];
        for id in required {
            require_rect(&harness.ctx, size, id);
        }
        assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.room.join").is_none());
        let create_join_texts = collect_shape_texts(&harness.output().shapes);
        for removed in ["Or enter Room ID and invitation manually", "Room ID", "Private invitation", "Join room"] {
            assert!(!create_join_texts.iter().any(|t| t == removed), "manual join entry `{removed}` must be removed: {create_join_texts:?}");
        }
        assert_eq!(komaphone_workspace::control_rect(&harness.ctx, "rooms.workroom"), komaphone_workspace::control_rect(&harness.ctx, "workspace.return"));

        let pill = require_rect(&harness.ctx, size, "account.pill");
        assert!(pill.right() <= size.x - WINDOWS_CAPTION_WIDTH, "account.pill overlaps Windows caption buttons at {size:?}: {pill:?}");
        assert_left_to_right(&harness.ctx, size, &["rooms.home", "rooms.workroom", "account.pill"], 4.0);
        assert_left_to_right(&harness.ctx, size, &["rooms.mode.animation", "rooms.mode.corpse"], 4.0);
        assert_left_to_right(&harness.ctx, size, &["rooms.join.link", "rooms.join.linkSubmit"], 4.0);
        assert_no_pairwise_overlap(
            &harness.ctx,
            size,
            &["rooms.mode.animation", "rooms.mode.corpse", "komaphone.room.create", "rooms.join.link", "rooms.join.linkSubmit"],
        );

        // Mode card switching.
        click_control(&mut harness, size, "rooms.mode.corpse");
        assert!(harness.state().ui.rooms.corpse);
        click_control(&mut harness, size, "rooms.mode.animation");
        assert!(!harness.state().ui.rooms.corpse);

        assert_in_room_lobby_and_exit(&mut harness, size, maya, alex);
    }
}

fn assert_in_room_lobby_and_exit(harness: &mut Wave2Harness, size: Vec2, maya: Participant, alex: Participant) {
    // In-room Lobby roster: 2 players + open slot, Host badge, Ready/Not ready, invite & leave controls.
    let room = make_room(
        "a",
        Mode::ExquisiteCorpse,
        Phase::Lobby,
        0,
        vec![MemberView { participant: maya, connected: true, ready: false }, MemberView { participant: alex, connected: true, ready: true }],
        None,
    );
    let room_id = room.id.as_str().to_owned();
    harness.state_mut().session.rooms.status.invitation_id = Some(RequestId::new(&"9".repeat(32)).expect("invite id"));
    harness.state_mut().session.rooms.status.room = Some(room);
    harness.run_steps(4);

    let in_room_ids = ["komaphone.room.ready", "komaphone.room.start", "komaphone.room.invite", "komaphone.room.leave"];
    for id in in_room_ids {
        require_rect(&harness.ctx, size, id);
    }
    assert_no_pairwise_overlap(&harness.ctx, size, &in_room_ids);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.room.revoke").is_none(), "komaphone.room.revoke must be removed");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.join.link").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.join.linkSubmit").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.copyId").is_none(), "rooms.copyId must be removed");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.invite.copySecret").is_none(), "rooms.invite.copySecret must be removed");
    // `Rooms.invitation` is intentionally private (HIC-09); without a created invitation in memory,
    // `rooms.invite.copyLink` stays absent while `format_room_invite_uri` round-trips below.
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.invite.copyLink").is_none());

    let texts = collect_shape_texts(&harness.output().shapes);
    let expected_count = format!("2/{}", photocraft_engine::party::MAX_PLAYERS);
    for expected in ["Maya", "Alex", "Host", "Ready", "Not ready", expected_count.as_str(), "Create private invitation"] {
        assert!(texts.iter().any(|t| t == expected), "missing `{expected}` in lobby: {texts:?}");
    }
    for removed in ["Copy invitation", "Copy room ID", "Revoke invitation"] {
        assert!(!texts.iter().any(|t| t == removed), "removed lobby button `{removed}` still present: {texts:?}");
    }
    assert!(texts.iter().any(|t| t.contains("Invite links expire after one hour")), "missing simplified expiry caption: {texts:?}");
    assert!(texts.iter().any(|t| t.contains("Open slot")), "missing open slot row: {texts:?}");
    assert!(!texts.iter().any(|t| t.to_ascii_lowercase().contains("submitted")), "must never fabricate peer submitted badges in lobby: {texts:?}");

    // `rooms.invite.copyLink` URI formatting & parsing round-trip (default and custom endpoint).
    let secret = "c".repeat(64);
    let uri_default = komaphone_rooms::format_room_invite_uri(&room_id, &secret, Some(DEFAULT_ENDPOINT));
    assert_eq!(uri_default, format!("komaphone://room/{room_id}?invite={secret}"));
    let parsed_default = file_open::parse_komaphone_room_uri(&uri_default).expect("parse default room uri");
    assert_eq!(
        (parsed_default.room_id.as_str(), parsed_default.invitation.as_str(), parsed_default.endpoint.as_deref()),
        (room_id.as_str(), secret.as_str(), None)
    );

    let uri_custom = komaphone_rooms::format_room_invite_uri(&room_id, &secret, Some("http://127.0.0.1:43127"));
    let parsed_custom = file_open::parse_komaphone_room_uri(&uri_custom).expect("parse custom room uri");
    assert_eq!(parsed_custom.endpoint.as_deref(), Some("http://127.0.0.1:43127"));

    // `rooms.home` exits the lobby, forgets lobby controls, and renders Home Hub in the in-room state.
    click_control(harness, size, "rooms.home");
    assert!(!komaphone_rooms::is_lobby_active(harness.state()));
    assert!(komaphone_workspace::is_home_active(harness.state()));
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.room.revoke").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.workroom").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.quickJoin.input").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.party.open").is_some());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.party.leave").is_some());

    // `rooms.workroom` exits the lobby back to an open solo drawing.
    harness.state_mut().run("komaphone.project.new", json!({})).expect("new solo doc");
    harness.state_mut().ui.rooms.open = true;
    harness.run_steps(4);
    assert!(komaphone_rooms::is_lobby_active(harness.state()));
    click_control(harness, size, "rooms.workroom");
    assert!(!komaphone_rooms::is_lobby_active(harness.state()));
    assert!(komaphone_workspace::control_rect(&harness.ctx, "tool.Brush").is_some());
}

// ========================================================================= 2. Signed-Out Room Deep-Link & HIC-09

#[test]
fn signed_out_room_deep_link_and_hic09_redaction() {
    let size = vec2(1280.0, 720.0);
    let room_id = "0123456789abcdef0123456789abcdef";
    let secret = "ROOM-SECRET-7788";
    let uri = format!("komaphone://room/{room_id}?invite={secret}&endpoint={DEFAULT_ENDPOINT}");

    let (mut harness, _tmp) = build_harness(size, false, true, true, |_| {});
    harness.state_mut().open_komaphone_uri(&uri).expect("open signed-out room URI");
    harness.run_steps(4);

    {
        let app = harness.state();
        assert!(app.ui.account.modal_open, "signed-out room URI must open inline Sign-In modal");
        assert_eq!(app.ui.account.post_sign_in, Some(PostSignInTarget::PartyGame { join_code: true }));
        let pending = app.ui.rooms.pending_room_invite.as_ref().expect("pending_room_invite must be stored");
        assert_eq!(pending.room_id, room_id);
        assert_eq!(pending.invitation, secret);
        assert_eq!(pending.endpoint.as_deref(), Some(DEFAULT_ENDPOINT));
        assert!(!komaphone_rooms::is_lobby_active(app));

        let dbg = format!("{:?}", app.ui);
        let serialized = serde_json::to_string(&app.ui).expect("serialize UiState");
        assert!(!dbg.contains(secret), "HIC-09: secret leaked in UiState Debug: {dbg}");
        assert!(!serialized.contains(secret), "HIC-09: secret leaked in UiState serde JSON");
        assert!(!app.ui.status.contains(secret), "HIC-09: secret leaked in ui.status");
    }
    let modal_texts = collect_shape_texts(&harness.output().shapes);
    assert!(!modal_texts.iter().any(|t| t.contains(secret)), "HIC-09: secret leaked into rendered UI shapes");

    // Transition into signed-in/paired -> modal auto-closes and full-window Party Lobby opens with invite preserved.
    set_signed_in_profile(harness.state_mut(), make_participant(0, "Maya"), true);
    harness.run_steps(5);

    {
        let app = harness.state();
        assert!(!app.ui.account.modal_open, "sign-in must auto-close inline modal");
        assert_eq!(app.ui.account.post_sign_in, None);
        assert!(komaphone_rooms::is_lobby_active(app), "sign-in must open full-window Party Lobby");
        assert!(app.ui.rooms.open);
        assert!(!app.ui.komaphone.home_open);
        let pending = app.ui.rooms.pending_room_invite.as_ref().expect("pending_room_invite must survive sign-in");
        assert_eq!(pending.room_id, room_id);
        assert_eq!(pending.invitation, secret);

        // HIC-09: secret also never leaks via join_link field.
        let mut ui_copy = app.ui.clone();
        ui_copy.rooms.join_link = uri.clone();
        assert!(!format!("{ui_copy:?}").contains(secret));
        assert!(!serde_json::to_string(&ui_copy).expect("serialize UiState").contains(secret));
        assert!(!app.ui.status.contains(secret));
    }
    let lobby_texts = collect_shape_texts(&harness.output().shapes);
    assert!(lobby_texts.iter().any(|t| t.contains("Invite link loaded")), "expected loaded-invite notice: {lobby_texts:?}");
    assert!(!lobby_texts.iter().any(|t| t.contains(secret)), "HIC-09: secret leaked into rendered Party Lobby");
}

// ========================================================================= 3. Auto-Open Round & Unsaved-Solo Guard

#[test]
fn auto_open_round_and_unsaved_solo_guard() {
    let size = vec2(1280.0, 720.0);
    let maya = make_participant(0, "Maya");
    let alex = make_participant(1, "Alex");
    let game = GameId::new(&"6".repeat(32)).expect("game id");
    let a0 = make_assignment(game, 0, 0, maya.id, 410);
    let a1 = make_assignment(game, 0, 1, maya.id, 411);

    let (mut harness, _tmp) = build_harness(size, false, true, true, {
        let maya = maya.clone();
        let alex = alex.clone();
        let a0 = a0.clone();
        move |app| {
            let room = make_room(
                "d",
                Mode::ExquisiteCorpse,
                Phase::Drawing,
                0,
                vec![MemberView { participant: maya.clone(), connected: true, ready: true }, MemberView { participant: alex, connected: true, ready: true }],
                Some(AssignmentView { assignment: a0, submitted: false, reference: None, background: None }),
            );
            set_signed_in_profile(app, maya, true);
            app.session.rooms.status.room = Some(room);
            app.ui.rooms.open = true;
        }
    });
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush a0 draft");
    harness.run_steps(4);

    assert_eq!(harness.state().ui.rooms.auto_opened_assignment, Some(a0.id));
    assert_eq!(harness.state().ui.rooms.pending_round_guard, None);
    assert!(matches!(harness.state().ui.rooms.round_cue, Some((0, _))), "round_cue must fire on auto-open: {:?}", harness.state().ui.rooms.round_cue);
    assert!(!harness.state().ui.rooms.open, "auto-open closes lobby into assigned drawing");
    assert!(komaphone_game_view::is_active_party_drawing(harness.state()));

    // Returning to Room via `party.backToRoom` does NOT re-open the same assignment.
    click_control(&mut harness, size, "party.backToRoom");
    assert!(harness.state().ui.rooms.open);
    assert!(komaphone_rooms::is_lobby_active(harness.state()));
    harness.run_steps(8);
    assert!(harness.state().ui.rooms.open, "returning to Room must stay in Room instead of re-opening a0");

    // Open a solo doc, dirty it with a stroke, exit lobby, and deliver round 2 (`a1`).
    harness.state_mut().ui.rooms.open = false;
    harness.state_mut().run("komaphone.project.new", json!({})).expect("new solo doc");
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush solo doc");
    let solo_id = harness.state().session.active().expect("solo doc").doc.id;
    harness
        .state_mut()
        .session
        .execute("paint.stroke", json!({"points": [[24, 24], [96, 96]], "size": 10, "color": [0.1, 0.2, 0.8, 1.0], "seed": 1}))
        .expect("stroke solo doc");
    assert!(!harness.state().session.local_document_saved(solo_id));

    {
        let room = harness.state_mut().session.rooms.status.room.as_mut().expect("room");
        room.round = 1;
        room.assignment = Some(AssignmentView { assignment: a1.clone(), submitted: false, reference: Some(Reference::Missing), background: None });
    }
    // Evaluate lifecycle synchronously before the background local-project autosave completes.
    komaphone_game_view::sync_round_lifecycle(harness.state_mut(), 50.0);
    assert_eq!(harness.state().ui.rooms.pending_round_guard, Some(a1.id), "unsaved solo doc must trigger pending_round_guard");
    assert_eq!(harness.state().session.active().expect("active").doc.id, solo_id);

    // Flush solo save, then hold an active brush stroke (`editing_in_progress == true`) across full
    // frames and confirm the guard stays active with the `komaphone.room.openDraft` bar visible.
    harness.state_mut().ui.rooms.corpse_view.height_drag = Some(CorpseHeightDrag {
        doc_id: solo_id,
        start_height: 512,
        safe_min: 128,
        preview_height: 512,
        grab_offset_doc_y_tenths: 0,
        clamped_by_artwork: false,
        clamped_by_limit: None,
    });
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush dirty solo doc");
    assert!(harness.state().session.local_document_saved(solo_id));
    komaphone_game_view::sync_round_lifecycle(harness.state_mut(), 51.0);
    assert_eq!(harness.state().ui.rooms.pending_round_guard, Some(a1.id), "active height drag must keep guard active");
    assert_eq!(harness.state().session.active().expect("active").doc.id, solo_id);

    // Also hold a live brush stroke (pointer down on the solo canvas) across full `PhotocraftApp`
    // frames so `frame.rs` keeps `pending_round_guard` active and renders the guard bar.
    harness.state_mut().ui.rooms.corpse_view.height_drag = None;
    let stroke_pos = Pos2::new(size.x * 0.5, size.y * 0.5);
    harness.state_mut().ui.tool = Tool::Brush;
    harness.event(Event::PointerMoved(stroke_pos));
    harness.event(Event::PointerButton { pos: stroke_pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() });
    // Note: keep a second guard check via `pending_round_guard` while pointer-down is held.
    harness.state_mut().session.rooms.status.room.as_mut().expect("room").assignment.as_mut().expect("assignment").assignment.id = a0.id;
    harness.step();
    harness.step();
    harness.state_mut().session.rooms.status.room.as_mut().expect("room").assignment.as_mut().expect("assignment").assignment.id = a1.id;
    harness.run_steps(3);
    assert_eq!(harness.state().ui.rooms.pending_round_guard, Some(a1.id), "active stroke must keep guard active");
    assert_eq!(harness.state().session.active().expect("active").doc.id, solo_id);
    require_rect(&harness.ctx, size, "komaphone.room.openDraft");
    let guard_texts = collect_shape_texts(&harness.output().shapes);
    assert!(guard_texts.iter().any(|t| t == "Round 2 is ready"), "missing guard bar headline: {guard_texts:?}");

    // Once active stroke ends and the solo doc is saved, sync opens `a1` cleanly.
    harness.event(Event::PointerButton { pos: stroke_pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() });
    harness.step();
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush after stroke");
    harness.run_steps(4);
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush a1 draft");
    harness.run_steps(3);
    assert_eq!(harness.state().ui.rooms.auto_opened_assignment, Some(a1.id));
    assert_eq!(harness.state().ui.rooms.pending_round_guard, None);
    assert!(komaphone_game_view::is_active_party_drawing(harness.state()));
}

// ========================================================================= 4. Party Banner, Collapsible Drawer & Honest R1/L2 Submit

fn assert_party_banner_and_drawer_at_size(size: Vec2, seam: Arc<RoomImage>) {
    let maya = make_participant(0, "Maya");
    let alex = make_participant(1, "BartholomewLong");
    let sam = make_participant(2, "ClementineLong");
    let (mut harness, _tmp) = build_harness(size, false, true, true, move |app| {
        setup_active_corpse_round(
            app,
            vec![
                MemberView { participant: maya.clone(), connected: true, ready: true },
                MemberView { participant: alex, connected: true, ready: true },
                MemberView { participant: sam, connected: false, ready: true },
            ],
            maya,
            false,
            None,
            Some(seam),
        );
    });

    assert!(komaphone_game_view::is_active_party_drawing(harness.state()));
    assert!(!komaphone_game_view::cached_hashes(&harness.ctx).is_empty(), "seam texture must be cached for round 2 at {size:?}");
    for solo_only in ["workspace.home", "workspace.room", "workspace.workroom", "workspace.saveToGallery", "komaphone.project.new"] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, solo_only).is_none(), "solo header `{solo_only}` leaked into party banner at {size:?}");
    }

    let caption_left = size.x - WINDOWS_CAPTION_WIDTH - 8.0;
    let banner_ids =
        ["party.backToRoom", "corpse.preset.256", "corpse.preset.512", "corpse.preset.1024", "party.refDrawer.toggle", "komaphone.room.submit", "account.pill"];
    for id in banner_ids {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= 0.0 && r.bottom() <= PARTY_BANNER_HEIGHT, "`{id}` outside 44px banner at {size:?}: {r:?}");
        assert!(r.right() <= caption_left + 0.05, "`{id}` overlaps caption buttons ({caption_left}) at {size:?}: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, &banner_ids, 0.0);

    let banner_texts: Vec<String> =
        collect_text_rects(&harness.output().shapes).into_iter().filter(|(_, r)| r.bottom() <= PARTY_BANNER_HEIGHT + 1.0).map(|(t, _)| t).collect();
    for expected in ["Corpse · Rd 2: Torso", "You", "Submit Drawing"] {
        assert!(banner_texts.iter().any(|t| t == expected), "missing `{expected}` at {size:?}: {banner_texts:?}");
    }
    assert!(!banner_texts.iter().any(|t| t.to_ascii_lowercase().contains("submitted")), "must not fabricate submitted in banner at {size:?}: {banner_texts:?}");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "tool.Brush").is_some());

    // Reference drawer defaults to collapsed and forgets drawer rects.
    assert!(!harness.state().ui.rooms.ref_drawer_open);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "party.refDrawer.close").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "corpse.height.input").is_none());

    // Toggle open via `party.refDrawer.toggle`, then close via `party.refDrawer.close`.
    click_control(&mut harness, size, "party.refDrawer.toggle");
    assert!(harness.state().ui.rooms.ref_drawer_open);
    for id in ["party.refDrawer.close", "corpse.height.input", "corpse.height.apply", "corpse.height.reset"] {
        require_rect(&harness.ctx, size, id);
    }

    click_control(&mut harness, size, "party.refDrawer.close");
    assert!(!harness.state().ui.rooms.ref_drawer_open);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "party.refDrawer.close").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "corpse.height.input").is_none());
}

#[test]
fn party_banner_collapsible_drawer_and_honest_submit() {
    let bands = make_corpse_bands();
    let seam = make_seam_strip_from_head(&bands[0]);
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        assert_party_banner_and_drawer_at_size(size, Arc::clone(&seam));
    }

    // Crop-guard auto-open, submission_error auto-open, Animation onion controls, and honest R1/L2 submit.
    let size = vec2(1280.0, 720.0);
    let maya = make_participant(0, "Maya");
    let alex = make_participant(1, "Alex");
    let (mut harness, _tmp) = build_harness(size, false, true, true, move |app| {
        setup_active_corpse_round(
            app,
            vec![MemberView { participant: maya.clone(), connected: true, ready: true }, MemberView { participant: alex, connected: true, ready: true }],
            maya,
            false,
            None,
            Some(seam),
        );
    });
    let assignment_id = harness.state().session.rooms.status.room.as_ref().unwrap().assignment.as_ref().unwrap().assignment.id;
    let doc_id = harness.state().session.active().expect("assigned doc").doc.id;

    // Shrink preset past painted artwork -> sets pending_crop_height & auto-opens drawer without cropping.
    harness
        .state_mut()
        .session
        .execute("paint.stroke", json!({"points": [[240, 420], [520, 445]], "size": 24, "color": [0.2, 0.3, 0.9, 1.0], "seed": 5}))
        .expect("paint bottom stroke");
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush bottom stroke");
    assert!(!harness.state().ui.rooms.ref_drawer_open);
    click_control(&mut harness, size, "corpse.preset.256");
    assert_eq!(harness.state().session.active().unwrap().doc.size.height, BAND_HEIGHT);
    assert_eq!(harness.state().ui.rooms.corpse_view.pending_crop_height, Some(256));
    assert!(harness.state().ui.rooms.ref_drawer_open);
    require_rect(&harness.ctx, size, "corpse.height.confirmCrop");
    click_control(&mut harness, size, "corpse.height.cancelCrop");
    click_control(&mut harness, size, "party.refDrawer.close");
    assert!(!harness.state().ui.rooms.ref_drawer_open);

    // Submission error also auto-opens the reference drawer.
    harness.state_mut().session.rooms.set_submission_error("upload failed");
    harness.run_steps(3);
    assert!(harness.state().ui.rooms.ref_drawer_open);
    harness.state_mut().session.rooms.clear_submission_error();
    click_control(&mut harness, size, "party.refDrawer.close");

    // Animation mode exposes `party.banner.onion` and `komaphone.animation.onion` while drawer is collapsed.
    harness.state_mut().session.rooms.status.room.as_mut().unwrap().mode = Mode::Animation { rotations: 2 };
    harness.run_steps(3);
    require_rect(&harness.ctx, size, "party.banner.onion");
    require_rect(&harness.ctx, size, "komaphone.animation.onion");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.mode.toggle").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "corpse.preset.256").is_none());
    assert!(collect_text_rects(&harness.output().shapes).iter().any(|(t, _)| t == "Prev Frame"), "Animation banner toggle must read Prev Frame");
    let before_onion = harness.state().ui.rooms.animation.onion_skin;
    click_control(&mut harness, size, "party.banner.onion");
    assert_eq!(harness.state().ui.rooms.animation.onion_skin, !before_onion);
    harness.state_mut().session.rooms.status.room.as_mut().unwrap().mode = Mode::ExquisiteCorpse;
    harness.run_steps(2);

    // Honest R1/L2 single-click submit: dirty doc -> click Submit queues pending_submit & displays "Saving & Submitting...".
    // Render `party_banner` directly on a standalone context so `poll_local_projects` (which has no
    // debounce) cannot complete the background SQLite save between pointer-down and pointer-up.
    harness
        .state_mut()
        .session
        .execute("paint.stroke", json!({"points": [[120, 120], [220, 180]], "size": 12, "color": [0.8, 0.2, 0.2, 1.0], "seed": 7}))
        .expect("dirty assigned doc");
    assert!(!harness.state().session.local_document_saved(doc_id));
    assert!(!harness.state().session.is_enabled("komaphone.room.submit"));

    let banner_ctx = egui::Context::default();
    PhotocraftApp::setup_context(&banner_ctx, ThemeKind::ProMedium);
    let screen = viewport_rect(size);
    let step_banner = |harness: &mut Wave2Harness, events: Vec<Event>| {
        let mut out = banner_ctx.run_ui(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() }, |ui| {
            komaphone_game_view::party_banner(harness.state_mut(), ui);
        });
        out.textures_delta.clear();
        out.shapes
    };
    step_banner(&mut harness, vec![]);
    let submit_pos = require_rect(&banner_ctx, size, "komaphone.room.submit").center();
    step_banner(
        &mut harness,
        vec![
            Event::PointerMoved(submit_pos),
            Event::PointerButton { pos: submit_pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() },
            Event::PointerButton { pos: submit_pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() },
        ],
    );
    assert_eq!(harness.state().ui.rooms.pending_submit, Some(assignment_id), "unsaved click must queue pending_submit");
    let queued_shapes = step_banner(&mut harness, vec![]);
    let queued_texts = collect_shape_texts(&queued_shapes);
    assert!(queued_texts.iter().any(|t| t == "Saving & Submitting..."), "expected queued CTA label: {queued_texts:?}");
    // Verify "Saving & Submitting..." fits cleanly without overlapping adjacent controls at 1280x720.
    assert_left_to_right(&banner_ctx, size, &["party.refDrawer.toggle", "komaphone.room.submit", "account.pill"], 0.0);

    // Error clears pending_submit cleanly without fabricating acceptance.
    harness.state_mut().session.rooms.status.error = Some("transient error".into());
    komaphone_game_view::sync_round_lifecycle(harness.state_mut(), 98.0);
    assert_eq!(harness.state().ui.rooms.pending_submit, None);
    assert!(!harness.state().session.rooms.status.room.as_ref().unwrap().assignment.as_ref().unwrap().submitted);
    harness.state_mut().session.rooms.status.error = None;
    harness.state_mut().ui.rooms.ref_drawer_open = false;

    // Re-queue, flush durable save, then step once -> clears pending_submit and fires `komaphone.room.submit` exactly once.
    harness.state_mut().ui.rooms.pending_submit = Some(assignment_id);
    harness.state_mut().session.flush_local_projects(Duration::from_secs(20)).expect("flush for submit");
    assert!(harness.state().session.local_document_saved(doc_id));
    assert!(harness.state().session.is_enabled("komaphone.room.submit"));
    komaphone_game_view::sync_round_lifecycle(harness.state_mut(), 99.0);
    assert_eq!(harness.state().ui.rooms.pending_submit, None, "pending_submit must clear before dispatch");
    assert!(
        harness.state().session.local_projects.has_pending()
            || harness.state().session.rooms.busy()
            || harness.state().session.rooms.submission_project().is_some(),
        "submit must have been dispatched once durable save completed"
    );
}

// ========================================================================= 5. Live Waiting Overlay

#[test]
fn live_waiting_overlay_honest_and_unobstructed() {
    let size = vec2(1280.0, 720.0);
    let maya = make_participant(0, "Maya");
    let alex = make_participant(1, "Alex");
    let sam = make_participant(2, "Sam");
    let (mut harness, _tmp) = build_harness(size, false, true, true, move |app| {
        setup_active_corpse_round(
            app,
            vec![
                MemberView { participant: maya.clone(), connected: true, ready: true },
                MemberView { participant: alex, connected: true, ready: true },
                MemberView { participant: sam, connected: false, ready: true },
            ],
            maya,
            true,
            Some(PauseReason::Disconnected),
            None,
        );
    });

    // Submit CTA is replaced by Submitted badge.
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.room.submit").is_none());

    // `party.backToRoom` sits in the 44px banner; Waiting overlay & its button sit strictly below 44px.
    let back_rect = require_rect(&harness.ctx, size, "party.backToRoom");
    assert!(back_rect.bottom() <= PARTY_BANNER_HEIGHT);
    let room_btn = require_rect(&harness.ctx, size, "party.waiting.room");
    assert!(room_btn.top() > PARTY_BANNER_HEIGHT, "waiting overlay must sit below 44px banner: {room_btn:?}");

    let text_rects = collect_text_rects(&harness.output().shapes);
    let title_rect = text_rects.iter().find(|(t, _)| t == "Submitted! Waiting for friends...").map(|(_, r)| *r).expect("missing waiting overlay heading");
    assert!(title_rect.top() > PARTY_BANNER_HEIGHT, "waiting overlay heading clipped by banner: {title_rect:?}");

    let texts: Vec<&str> = text_rects.iter().map(|(t, _)| t.as_str()).collect();
    assert!(texts.contains(&"You · Submitted"));
    assert!(texts.contains(&"Online"));
    assert!(texts.contains(&"Disconnected"));
    assert!(texts.contains(&"Waiting for a disconnected player"));
    assert!(texts.contains(&"Resume"));
    assert!(texts.contains(&"Skip Sam with placeholder"));
    assert!(texts.contains(&"End and keep incomplete game"));
    assert!(texts.contains(&"Open Party Room"));
    for peer in ["Alex", "Sam"] {
        assert!(!texts.iter().any(|t| t.contains(peer) && t.to_ascii_lowercase().contains("submitted")), "must never fabricate peer submitted for {peer}");
    }

    // `party.backToRoom` remains clickable and unobstructed while Waiting overlay is shown.
    click_control(&mut harness, size, "party.backToRoom");
    assert!(komaphone_rooms::is_lobby_active(harness.state()));
    assert!(komaphone_workspace::control_rect(&harness.ctx, "party.waiting.room").is_none());

    // Re-open canvas, then click `party.waiting.room` -> also opens Party Room and hides overlay.
    harness.state_mut().ui.rooms.open = false;
    harness.run_steps(4);
    click_control(&mut harness, size, "party.waiting.room");
    assert!(komaphone_rooms::is_lobby_active(harness.state()));
    assert!(komaphone_workspace::control_rect(&harness.ctx, "party.waiting.room").is_none());
}

// ========================================================================= 6. Full-Window Party Reveal Stage

fn assert_corpse_reveal_at_size(size: Vec2, bands: [Arc<RoomImage>; 3]) {
    let (harness, _tmp) = build_harness(size, false, true, true, move |app| {
        populate_corpse_reveal_room([BAND_HEIGHT, BAND_HEIGHT, BAND_HEIGHT], Some(&bands), app, 3);
    });

    assert!(komaphone_game_view::has_reveal(harness.state()));
    for forbidden in REVEAL_FORBIDDEN_CHROME {
        assert!(komaphone_workspace::control_rect(&harness.ctx, forbidden).is_none(), "chrome `{forbidden}` leaked onto Reveal at {size:?}");
    }

    let top_ids = ["reveal.home", "komaphone.gallery.download", "reveal.export", "reveal.remix", "reveal.openGallery", "account.pill"];
    assert_left_to_right(&harness.ctx, size, &top_ids, 2.0);
    let pill = require_rect(&harness.ctx, size, "account.pill");
    assert!(pill.right() <= size.x - WINDOWS_CAPTION_WIDTH, "account.pill overlaps captions at {size:?}: {pill:?}");

    // Guard against full-height 48 px stretched `mode_pill` regression in the Reveal top bar.
    let mode_label = collect_text_rects(&harness.output().shapes)
        .into_iter()
        .find(|(t, r)| t == "Exquisite Corpse" && r.bottom() <= 48.0)
        .map(|(_, r)| r)
        .expect("missing Exquisite Corpse mode pill in top bar");
    let mode_pill_rects: Vec<Rect> = harness
        .output()
        .shapes
        .iter()
        .filter_map(|cs| match &cs.shape {
            Shape::Rect(r) if r.rect.bottom() <= 48.5 && r.rect.width() < 260.0 && r.rect.contains(mode_label.center()) => Some(r.rect),
            _ => None,
        })
        .collect();
    assert!(!mode_pill_rects.is_empty(), "expected enclosing mode_pill rect at {size:?}");
    for r in mode_pill_rects {
        assert!(r.height() <= 26.0, "mode_pill stretched vertically in top bar at {size:?}: {r:?}");
    }

    let bottom_ids = ["komaphone.room.next", "komaphone.room.archive", "reveal.room", "reveal.returnHome"];
    assert_left_to_right(&harness.ctx, size, &bottom_ids, 2.0);

    for id in [
        "reveal.mode.creature",
        "reveal.mode.partReplay",
        "corpse.reveal.head",
        "corpse.reveal.torso",
        "corpse.reveal.full",
        "corpse.reveal.fit",
        "corpse.reveal.zoomOut",
        "corpse.reveal.zoomIn",
    ] {
        require_rect(&harness.ctx, size, id);
    }

    // Painted 3-band textured quads are adjacent with zero seam gap and uncapped width (> 300px at 1600x900).
    let mut quads = collect_textured_quads(&harness.output().shapes, true);
    quads.sort_by(|a, b| a.1.top().total_cmp(&b.1.top()));
    assert_eq!(quads.len(), 3, "expected 3 painted corpse bands at {size:?}, got {quads:?}");
    let union = quads.iter().fold(Rect::NOTHING, |acc, (_, r)| acc.union(*r));
    assert!(viewport_rect(size).contains_rect(union), "corpse reveal clipped at {size:?}: {union:?}");
    assert!((quads[0].1.bottom() - quads[1].1.top()).abs() < 0.05, "head/torso seam gap at {size:?}: {:?} vs {:?}", quads[0].1, quads[1].1);
    assert!((quads[1].1.bottom() - quads[2].1.top()).abs() < 0.05, "torso/legs seam gap at {size:?}: {:?} vs {:?}", quads[1].1, quads[2].1);
    if size.x >= 1600.0 {
        assert!(union.width() > 300.0, "expected uncapped 1024x1536 reveal width > 300 px at 1600x900, got {}", union.width());
    }
}

fn assert_animation_reveal_at_size(size: Vec2) {
    let (mut harness, _tmp) = build_harness(size, false, false, false, |app| {
        let maya = make_participant(0, "Maya");
        let alex = make_participant(1, "Alex");
        let members =
            vec![MemberView { participant: maya.clone(), connected: true, ready: true }, MemberView { participant: alex, connected: true, ready: true }];
        let game = GameId::new(&"9".repeat(32)).expect("game id");
        let mut room = make_room("f", Mode::Animation { rotations: 1 }, Phase::Reveal, 1, members.clone(), None);
        for chain in 0..2u8 {
            for round in 0..2u8 {
                let player = members[usize::from((chain + round) % 2)].participant.id;
                let assignment = make_assignment(game, chain, round, player, 600 + u16::from(chain) * 8 + u16::from(round));
                room.reveal.push(RevealedEntry::Missing { assignment, reason: "Fixture frame".into() });
            }
        }
        set_signed_in_profile(app, maya, true);
        app.session.rooms.status.room = Some(room);
        app.ui.rooms.open = false;
        app.ui.rooms.view_reveal = true;
        app.ui.rooms.announced_reveal = Some(game);
    });

    assert!(!harness.state().session.gallery.available());
    for forbidden in REVEAL_FORBIDDEN_CHROME {
        assert!(komaphone_workspace::control_rect(&harness.ctx, forbidden).is_none(), "chrome `{forbidden}` leaked onto Anim Reveal at {size:?}");
    }
    assert_left_to_right(
        &harness.ctx,
        size,
        &["reveal.home", "komaphone.gallery.download", "reveal.export", "reveal.remix", "reveal.openGallery", "account.pill"],
        2.0,
    );
    assert_left_to_right(&harness.ctx, size, &["komaphone.room.next", "komaphone.room.archive", "reveal.room", "reveal.returnHome"], 2.0);
    for id in [
        "reveal.mode.animation",
        "reveal.mode.timelapse",
        "komaphone.animation.chain.0",
        "komaphone.animation.play",
        "komaphone.animation.loop",
        "komaphone.animation.speed",
        "komaphone.animation.frame",
        "komaphone.animation.notes",
    ] {
        require_rect(&harness.ctx, size, id);
    }

    click_control(&mut harness, size, "reveal.mode.timelapse");
    assert_eq!(harness.state().ui.rooms.reveal_pending_action, None);
    assert!(!harness.state().ui.rooms.reveal_timelapse_active);
    let texts = collect_shape_texts(&harness.output().shapes);
    assert!(texts.iter().any(|t| t.contains(UNAVAILABLE_GALLERY_NOTICE)), "missing unavailable-gallery notice at {size:?}: {texts:?}");

    click_control(&mut harness, size, "reveal.mode.animation");
    let after = collect_shape_texts(&harness.output().shapes);
    assert!(!after.iter().any(|t| t.contains(UNAVAILABLE_GALLERY_NOTICE)), "notice should clear on return to animation mode");
}

#[test]
fn full_window_party_reveal_stage_corpse_and_animation() {
    let bands = make_corpse_bands();

    // 6a. Exquisite Corpse at 1280x720 and 1600x900: uncapped width, seams, bars, mode pill height.
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        assert_corpse_reveal_at_size(size, bands.clone());
    }

    // 6b. 3-step curtain, zoom/fit controls, and Part Replay switcher (`reveal.partReplay.0..2`).
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, true, false, move |app| {
        let (room, game) = populate_corpse_reveal_room([BAND_HEIGHT, BAND_HEIGHT, BAND_HEIGHT], Some(&bands), app, 1);
        let entry_id = ProjectId::new(game.as_str()).expect("entry id");
        let actor = room.members[0].participant.id;
        let manifest = GalleryManifest::from_reveal(entry_id, &room, actor, "2026-12-16T00:00:00Z".into()).expect("manifest");
        app.session.gallery.items.push(GalleryItem {
            id: entry_id,
            title: "Exquisite Corpse".into(),
            kind: "creature".into(),
            authors: vec!["Maya".into(), "Alex".into(), "Sam".into()],
            updated_at: "2026-12-16T00:00:00Z".into(),
            favorite: false,
            trashed: false,
            complete: true,
            draft: false,
            revision: 1,
            state: "Saved".into(),
            source_projects: vec![],
            saved_matches_head: false,
            has_saved_copy: true,
            has_unsaved_edits: false,
            untouched_blank: false,
            covered_by_game: false,
        });
        app.session.gallery.active = Some(Arc::new(manifest));
    });
    assert_eq!(harness.state().ui.rooms.corpse_view.visible_parts, 1);
    assert!(collect_shape_texts(&harness.output().shapes).iter().any(|t| t == "Not revealed yet"));
    click_control(&mut harness, size, "corpse.reveal.torso");
    assert_eq!(harness.state().ui.rooms.corpse_view.visible_parts, 2);
    click_control(&mut harness, size, "corpse.reveal.full");
    assert_eq!(harness.state().ui.rooms.corpse_view.visible_parts, 3);
    // Per-part inspection buttons isolate Head/Torso/Legs and return to Full; stepping curtain clears isolation.
    click_control(&mut harness, size, "corpse.inspect.1");
    assert_eq!(harness.state().ui.rooms.corpse_view.isolated_part, Some(1));
    click_control(&mut harness, size, "corpse.inspect.full");
    assert_eq!(harness.state().ui.rooms.corpse_view.isolated_part, None);
    click_control(&mut harness, size, "corpse.inspect.2");
    assert_eq!(harness.state().ui.rooms.corpse_view.isolated_part, Some(2));
    click_control(&mut harness, size, "corpse.reveal.head");
    assert_eq!(harness.state().ui.rooms.corpse_view.visible_parts, 1);
    assert_eq!(harness.state().ui.rooms.corpse_view.isolated_part, None);

    click_control(&mut harness, size, "corpse.reveal.zoomIn");
    let zoomed_in = harness.state().ui.rooms.corpse_view.reveal_zoom;
    assert!(zoomed_in > 0.0, "zoomIn must set explicit zoom");
    click_control(&mut harness, size, "corpse.reveal.zoomOut");
    assert!(harness.state().ui.rooms.corpse_view.reveal_zoom < zoomed_in, "zoomOut must decrease zoom");
    click_control(&mut harness, size, "corpse.reveal.fit");
    assert_eq!(harness.state().ui.rooms.corpse_view.reveal_zoom, 0.0, "fit must reset zoom to auto-fit");

    click_control(&mut harness, size, "reveal.mode.partReplay");
    assert!(harness.state().ui.rooms.reveal_timelapse_active);
    require_rect(&harness.ctx, size, "reveal.partReplay.0");
    require_rect(&harness.ctx, size, "reveal.partReplay.1");
    require_rect(&harness.ctx, size, "reveal.partReplay.2");
    click_control(&mut harness, size, "reveal.partReplay.1");
    assert_eq!(harness.state().ui.rooms.reveal_part_replay_index, 1);
    click_control(&mut harness, size, "reveal.partReplay.2");
    assert_eq!(harness.state().ui.rooms.reveal_part_replay_index, 2);
    click_control(&mut harness, size, "reveal.mode.creature");
    assert!(!harness.state().ui.rooms.reveal_timelapse_active);

    // 6c. Auto-fits max-height `1024 × 6144` creature without clipping.
    let tall_band = Arc::new(RoomImage { width: CORPSE_WIDTH, height: 2048, rgba: vec![210; (CORPSE_WIDTH * 2048 * 4) as usize] });
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        let tb = [Arc::clone(&tall_band), Arc::clone(&tall_band), Arc::clone(&tall_band)];
        let (harness, _tmp) = build_harness(size, false, false, false, move |app| {
            populate_corpse_reveal_room([2048, 2048, 2048], Some(&tb), app, 3);
        });
        let quads = collect_textured_quads(&harness.output().shapes, false);
        let union = quads.iter().fold(Rect::NOTHING, |acc, (_, r)| acc.union(*r));
        assert!(union.width() >= 10.0 && union.height() >= 100.0, "expected painted 1024x6144 creature at {size:?}: {union:?}");
        assert!(viewport_rect(size).contains_rect(union), "1024x6144 creature clipped outside {size:?}: {union:?}");
    }

    // 6d. Animation reveal: controls present at 1280x720 & 1600x900, and graceful unavailable-gallery notice.
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        assert_animation_reveal_at_size(size);
    }
}

// ========================================================================= Visual QA Offscreen Screenshot Capture

fn render_wave2_screenshot(
    out_dir: &Path,
    filename: &str,
    size: Vec2,
    with_local_projects: bool,
    with_rooms: bool,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
) {
    let (mut harness, _tmp) = build_harness(size, true, with_local_projects, with_rooms, configure);
    harness.run_steps(10);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!(img.width(), size.x as u32);
    assert_eq!(img.height(), size.y as u32);
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

fn paint_sample_torso_sketch(app: &mut PhotocraftApp) {
    // Draw a few crisp strokes onto the active Exquisite Corpse Torso draft so the canvas looks alive.
    let strokes = [
        json!({"points": [[435, 0], [435, 90], [365, 110], [365, 420]], "size": 10, "color": [0.20, 0.24, 0.34, 1.0], "seed": 11}),
        json!({"points": [[589, 0], [589, 90], [659, 110], [659, 420]], "size": 10, "color": [0.20, 0.24, 0.34, 1.0], "seed": 12}),
        json!({"points": [[365, 110], [659, 110]], "size": 10, "color": [0.76, 0.58, 0.30, 1.0], "seed": 13}),
        json!({"points": [[460, 210], [512, 165], [564, 210], [512, 255], [460, 210]], "size": 12, "color": [0.22, 0.66, 0.56, 1.0], "seed": 14}),
        json!({"points": [[405, 420], [619, 420]], "size": 8, "color": [0.20, 0.24, 0.34, 1.0], "seed": 15}),
    ];
    for stroke in strokes {
        let _ = app.session.execute("paint.stroke", stroke);
    }
    let _ = app.session.flush_local_projects(Duration::from_secs(20));
}

#[test]
fn wave2_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_WAVE2_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

    let bands = make_corpse_bands();
    let seam = make_seam_strip_from_head(&bands[0]);

    // 1 & 2: Full-window Party Lobby (Create/Join mode cards) at 1280x720 and 1600x900.
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        render_wave2_screenshot(&out_dir, &format!("lobby-create-join-{tag}.png"), size, true, true, |app| {
            set_signed_in_profile(app, make_participant(0, "Maya"), true);
            app.ui.rooms.open = true;
            app.ui.komaphone.home_open = false;
        });
    }

    // 3: Full-window Party Lobby inside an active 2-player room (roster + open slot + invite controls) at 1280x720.
    render_wave2_screenshot(&out_dir, "lobby-in-room-1280x720.png", vec2(1280.0, 720.0), true, true, |app| {
        let maya = make_participant(0, "Maya");
        let alex = make_participant(1, "Alex");
        let room = make_room(
            "a",
            Mode::ExquisiteCorpse,
            Phase::Lobby,
            0,
            vec![MemberView { participant: maya.clone(), connected: true, ready: false }, MemberView { participant: alex, connected: true, ready: true }],
            None,
        );
        set_signed_in_profile(app, maya, true);
        app.session.rooms.status.invitation_id = Some(RequestId::new(&"9".repeat(32)).expect("invite id"));
        app.session.rooms.status.room = Some(room);
        app.ui.rooms.open = true;
        app.ui.komaphone.home_open = false;
    });

    // 4: In-round 44 px Party Banner (Corpse Rd 2: Torso, 3 players, timer, 256/512/1024 presets, emerald Submit, collapsed drawer) at 1280x720.
    {
        let seam_clone = Arc::clone(&seam);
        render_wave2_screenshot(&out_dir, "party-banner-corpse-1280x720.png", vec2(1280.0, 720.0), true, true, move |app| {
            let maya = make_participant(0, "Maya");
            let alex = make_participant(1, "Alex");
            let sam = make_participant(2, "Sam");
            setup_active_corpse_round(
                app,
                vec![
                    MemberView { participant: maya.clone(), connected: true, ready: true },
                    MemberView { participant: alex, connected: true, ready: true },
                    MemberView { participant: sam, connected: true, ready: true },
                ],
                maya,
                false,
                None,
                Some(seam_clone),
            );
            paint_sample_torso_sketch(app);
            app.ui.rooms.ref_drawer_open = false;
        });
    }

    // 5: Same in-round 44 px Party Banner at 1600x900 with ref/note drawer expanded.
    {
        let seam_clone = Arc::clone(&seam);
        render_wave2_screenshot(&out_dir, "party-banner-corpse-1600x900.png", vec2(1600.0, 900.0), true, true, move |app| {
            let maya = make_participant(0, "Maya");
            let alex = make_participant(1, "Alex");
            let sam = make_participant(2, "Sam");
            setup_active_corpse_round(
                app,
                vec![
                    MemberView { participant: maya.clone(), connected: true, ready: true },
                    MemberView { participant: alex, connected: true, ready: true },
                    MemberView { participant: sam, connected: true, ready: true },
                ],
                maya,
                false,
                None,
                Some(seam_clone),
            );
            paint_sample_torso_sketch(app);
            app.ui.rooms.ref_drawer_open = true;
        });
    }

    // 6: Live Waiting Overlay after submitting (below 44 px banner, honest checklist, host controls) at 1280x720.
    {
        let seam_clone = Arc::clone(&seam);
        render_wave2_screenshot(&out_dir, "party-waiting-overlay-1280x720.png", vec2(1280.0, 720.0), true, true, move |app| {
            let maya = make_participant(0, "Maya");
            let alex = make_participant(1, "Alex");
            let sam = make_participant(2, "Sam");
            setup_active_corpse_round(
                app,
                vec![
                    MemberView { participant: maya.clone(), connected: true, ready: true },
                    MemberView { participant: alex, connected: true, ready: true },
                    MemberView { participant: sam, connected: false, ready: true },
                ],
                maya,
                false,
                Some(PauseReason::Disconnected),
                Some(seam_clone),
            );
            paint_sample_torso_sketch(app);
            app.session.rooms.status.room.as_mut().expect("room").assignment.as_mut().expect("assignment").submitted = true;
            app.ui.rooms.ref_drawer_open = false;
        });
    }

    // 7 & 8: Full-window Reveal Stage with uncapped 3-part Exquisite Corpse at 1280x720 and 1600x900.
    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        let bands_clone = bands.clone();
        render_wave2_screenshot(&out_dir, &format!("reveal-corpse-{tag}.png"), size, true, true, move |app| {
            populate_corpse_reveal_room([BAND_HEIGHT, BAND_HEIGHT, BAND_HEIGHT], Some(&bands_clone), app, 3);
        });
    }
}

fn make_eight_members() -> Vec<MemberView> {
    let names = ["Maya", "Alex", "Sam", "Nora", "Devon", "Priya", "Luca", "Hana"];
    names
        .iter()
        .enumerate()
        .map(|(i, name)| MemberView { participant: make_participant(i as u8, name), connected: i != 4, ready: i % 2 == 1 || i == 0 })
        .collect()
}

fn make_anim_frame_image(bg: (u8, u8, u8), circle_x: f32, accent: (u8, u8, u8)) -> Arc<RoomImage> {
    let w = photocraft_engine::party::ANIMATION_WIDTH;
    let h = photocraft_engine::party::ANIMATION_HEIGHT;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let dx = (fx - circle_x) * 1.5;
            let dy = fy - 0.52;
            let d = (dx * dx + dy * dy).sqrt();
            let mut rgb = bg;
            if x % 96 == 0 || y % 96 == 0 {
                rgb = (rgb.0.saturating_sub(8), rgb.1.saturating_sub(8), rgb.2.saturating_sub(8));
            }
            if d < 0.16 {
                rgb = if d > 0.14 { (32, 36, 44) } else { accent };
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = rgb.0;
            rgba[idx + 1] = rgb.1;
            rgba[idx + 2] = rgb.2;
            rgba[idx + 3] = 255;
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn make_incoming_guide_image() -> Arc<RoomImage> {
    let w = photocraft_engine::party::ANIMATION_WIDTH;
    let h = photocraft_engine::party::ANIMATION_HEIGHT;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            // Dashed blue motion arc across the middle of the frame (transparent elsewhere).
            let arc_y = 0.52 - (0.16 * ((fx - 0.25) / 0.5 * std::f32::consts::PI).sin());
            if (0.25..=0.75).contains(&fx) && (fy - arc_y).abs() < 0.008 && ((x / 20) % 2 == 0) {
                let idx = ((y * w + x) * 4) as usize;
                rgba[idx] = 44;
                rgba[idx + 1] = 148;
                rgba[idx + 2] = 240;
                rgba[idx + 3] = 235;
            }
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

#[test]
fn batch6_visual_screenshots() {
    let Ok(dir) = std::env::var("KOMAPHONE_BATCH6_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create Batch 6 screenshot output dir");
    let size = vec2(1280.0, 720.0);

    let bands = make_corpse_bands();
    let seam = make_seam_strip_from_head(&bands[0]);

    // 1. 8-player Lobby (host view) with inline 2-step kick confirmation open on Alex.
    {
        let (mut harness, _tmp) = build_harness(size, true, true, true, |app| {
            let members = make_eight_members();
            let host = members[0].participant.clone();
            let target = members[1].participant.id;
            let room = make_room("a", Mode::Animation { rotations: 2 }, Phase::Lobby, 0, members, None);
            let room_id = room.id;
            set_signed_in_profile(app, host, true);
            app.session.rooms.status.invitation_id = Some(RequestId::new(&"9".repeat(32)).expect("invite id"));
            app.session.rooms.status.room = Some(room);
            app.ui.rooms.open = true;
            app.ui.komaphone.home_open = false;
            app.ui.rooms.pending_kick_room = Some(room_id);
            app.ui.rooms.pending_kick = Some(target);
        });
        harness.run_steps(10);
        harness.render().expect("render 01").save(out_dir.join("01-lobby-8p-host-1280x720.png")).expect("save 01");
    }

    // 2. 1-player Lobby with single collapsed open-slot row ("up to 7 more friends can join").
    render_wave2_screenshot(&out_dir, "02-lobby-1p-open-slot-1280x720.png", size, true, true, |app| {
        let maya = make_participant(0, "Maya");
        let room = make_room(
            "a",
            Mode::Animation { rotations: 2 },
            Phase::Lobby,
            0,
            vec![MemberView { participant: maya.clone(), connected: true, ready: false }],
            None,
        );
        set_signed_in_profile(app, maya, true);
        app.session.rooms.status.room = Some(room);
        app.ui.rooms.open = true;
        app.ui.komaphone.home_open = false;
    });

    // 3. Lobby Create/Join with persistent kicked notice banner.
    render_wave2_screenshot(&out_dir, "03-lobby-kicked-banner-1280x720.png", size, true, true, |app| {
        set_signed_in_profile(app, make_participant(1, "Alex"), true);
        app.session.rooms.status.removed_notice = Some("You were removed by the host".into());
        app.session.rooms.status.notice = Some("You were removed by the host".into());
        app.ui.rooms.open = true;
        app.ui.komaphone.home_open = false;
    });

    // 4. Home Hub with persistent kicked notice banner and "2–8 Players" badge.
    render_wave2_screenshot(&out_dir, "04-home-kicked-banner-1280x720.png", size, true, true, |app| {
        set_signed_in_profile(app, make_participant(1, "Alex"), true);
        app.session.rooms.status.removed_notice = Some("You were removed by the host".into());
        app.ui.rooms.open = false;
        app.ui.komaphone.home_open = true;
    });

    // 5. Exquisite Corpse active round with previous-player height-change notice (768 px).
    {
        let seam_clone = Arc::clone(&seam);
        render_wave2_screenshot(&out_dir, "05-corpse-prev-height-notice-1280x720.png", size, true, true, move |app| {
            let members = make_eight_members();
            let maya = members[0].participant.clone();
            setup_active_corpse_round(app, members, maya, false, None, Some(seam_clone));
            if let Some(Reference::Seam { source_height, .. }) =
                app.session.rooms.status.room.as_mut().and_then(|r| r.assignment.as_mut()).and_then(|a| a.reference.as_mut())
            {
                *source_height = Some(768);
            }
            paint_sample_torso_sketch(app);
            app.ui.rooms.ref_drawer_open = false;
        });
    }

    // 6. Animation Guide editing mode (8 players, Draw Guide active, warning banner, incoming guide + drawer, pinned Layers row).
    {
        let prev_img = make_anim_frame_image((242, 238, 230), 0.36, (220, 108, 72));
        let inc_guide = make_incoming_guide_image();
        let (mut harness, _tmp) = build_harness(size, true, true, true, move |app| {
            let members = make_eight_members();
            let actor = members[0].participant.clone();
            let game = GameId::new(&"8".repeat(32)).expect("game id");
            let assignment = make_assignment(game, 7, 1, actor.id, 601);
            let prev_asset = make_asset(301, 4096);
            let guide_asset = make_asset(302, 2048);
            let mut room = make_room(
                "d",
                Mode::Animation { rotations: 2 },
                Phase::Drawing,
                1,
                members,
                Some(AssignmentView {
                    assignment: assignment.clone(),
                    submitted: false,
                    reference: Some(Reference::Animation {
                        image: prev_asset,
                        note: "Bounce the ball along the blue arc!".into(),
                        guide: Some(guide_asset),
                        foreground: None,
                    }),
                    background: None,
                }),
            );
            room.deadline_ms = Some(current_unix_ms().saturating_add(142_000));
            set_signed_in_profile(app, actor, true);
            app.session.rooms.status.note_draft = Some(NoteDraft { assignment: assignment.id, note: String::new() });
            app.session.rooms.status.room = Some(room);
            app.session.rooms.media.reconcile(&app.session.rooms.status);
            app.session.rooms.media.images.insert(prev_asset.hash, prev_img);
            app.session.rooms.media.images.insert(guide_asset.hash, inc_guide);
            app.ui.rooms.auto_opened_assignment = Some(assignment.id);
            app.ui.rooms.round_cue = None;
            app.ui.rooms.open = false;
            app.ui.rooms.ref_drawer_open = true;
            app.ui.rooms.animation.onion_skin = true;
            app.ui.rooms.animation.onion_opacity = 0.28;
            app.ui.rooms.animation.guide_overlay = true;
            app.ui.rooms.animation.guide_opacity = 0.85;
            app.session.open_room_draft().expect("open animation draft");
            app.session.flush_local_projects(Duration::from_secs(20)).expect("flush draft");
            let _ = app.session.execute(
                "paint.stroke",
                json!({"points": [[680, 420], [740, 380], [800, 420], [740, 460], [680, 420]], "size": 24, "color": [0.18, 0.26, 0.44, 1.0], "seed": 21}),
            );
            app.session.execute("komaphone.animation.setGuideMode", json!({"enabled": true})).expect("enter guide mode");
            let _ = app
                .session
                .execute("paint.stroke", json!({"points": [[820, 420], [980, 480], [1120, 560]], "size": 14, "color": [0.92, 0.56, 0.12, 0.95], "seed": 22}));
            let _ = app
                .session
                .execute("paint.stroke", json!({"points": [[1080, 520], [1120, 560], [1070, 575]], "size": 14, "color": [0.92, 0.56, 0.12, 0.95], "seed": 23}));
        });
        harness.run_steps(10);
        assert!(harness.state().session.rooms.status.room.is_some(), "06 lost synthetic room state");
        assert!(harness.state().session.animation_guide_editing(), "06 must stay in guide editing mode");
        require_rect(&harness.ctx, size, "party.banner.guide");
        require_rect(&harness.ctx, size, "party.guide.exit");
        require_rect(&harness.ctx, size, "studio.guide.row");
        harness.render().expect("render 06").save(out_dir.join("06-animation-guide-editing-1280x720.png")).expect("save 06");
    }

    // 7. 8-player Animation Reveal with wrapped chain chips & clean caption placement.
    {
        let frame0 = make_anim_frame_image((240, 242, 246), 0.34, (72, 136, 212));
        let frame1 = make_anim_frame_image((244, 240, 234), 0.56, (218, 114, 72));
        let (mut harness, _tmp) = build_harness(size, true, true, true, move |app| {
            let members = make_eight_members();
            let maya = members[0].participant.clone();
            let game = GameId::new(&"9".repeat(32)).expect("game id");
            let mut room = make_room("e", Mode::Animation { rotations: 2 }, Phase::Reveal, 15, members.clone(), None);
            let a0 = make_asset(401, 4096);
            let a1 = make_asset(402, 4096);
            for chain in 0..8u8 {
                for round in 0..16u8 {
                    let player = members[usize::from((chain + round) % 8)].participant.id;
                    let asgn = make_assignment(game, chain, round, player, 700 + u16::from(chain) * 16 + u16::from(round));
                    let asset = if round % 2 == 0 { a0 } else { a1 };
                    room.reveal.push(make_artwork_entry(asgn, asset, photocraft_engine::party::ANIMATION_WIDTH, photocraft_engine::party::ANIMATION_HEIGHT));
                }
            }
            set_signed_in_profile(app, maya, true);
            app.session.rooms.status.reveal_position = Some(RevealPosition { game, chain: 2, frame: 1, fps: 6, looping: true, visible_parts: 1 });
            app.session.rooms.status.room = Some(room);
            app.session.rooms.media.reconcile(&app.session.rooms.status);
            app.session.rooms.media.images.insert(a0.hash, frame0);
            app.session.rooms.media.images.insert(a1.hash, frame1);
            app.ui.rooms.open = false;
            app.ui.rooms.view_reveal = true;
            app.ui.rooms.announced_reveal = Some(game);
            app.ui.rooms.restored_reveal = Some(game);
            app.ui.rooms.animation.game = Some(game);
            app.ui.rooms.animation.chain = 2;
            app.ui.rooms.animation.frame = 1;
        });
        harness.run_steps(10);
        assert!(komaphone_game_view::has_reveal(harness.state()), "07 must show Animation reveal");
        require_rect(&harness.ctx, size, "komaphone.animation.chain.7");
        harness.render().expect("render 07").save(out_dir.join("07-animation-reveal-8p-1280x720.png")).expect("save 07");
    }

    // 8. 8-player Exquisite Corpse Reveal with Creature 1..8 on dedicated row.
    {
        let bands_clone = bands.clone();
        render_wave2_screenshot(&out_dir, "08-corpse-reveal-8p-1280x720.png", size, true, true, move |app| {
            let members = make_eight_members();
            let maya = members[0].participant.clone();
            let game = GameId::new(&"f".repeat(32)).expect("game id");
            let mut room = make_room("f", Mode::ExquisiteCorpse, Phase::Reveal, 2, members.clone(), None);
            let assets = [make_asset(501, 4096), make_asset(502, 4096), make_asset(503, 4096)];
            for chain in 0..8u8 {
                for round in 0..3u8 {
                    let player = members[usize::from((chain + round) % 8)].participant.id;
                    let asgn = make_assignment(game, chain, round, player, 900 + u16::from(chain) * 8 + u16::from(round));
                    room.reveal.push(make_artwork_entry(asgn, assets[usize::from(round)], CORPSE_WIDTH, BAND_HEIGHT));
                }
            }
            set_signed_in_profile(app, maya, true);
            app.session.rooms.status.reveal_position = Some(RevealPosition { game, chain: 4, frame: 0, fps: 6, looping: true, visible_parts: 3 });
            app.session.rooms.status.room = Some(room);
            app.session.rooms.media.reconcile(&app.session.rooms.status);
            for (asset, img) in assets.iter().zip(bands_clone.iter()) {
                app.session.rooms.media.images.insert(asset.hash, Arc::clone(img));
            }
            app.ui.rooms.open = false;
            app.ui.rooms.view_reveal = true;
            app.ui.rooms.announced_reveal = Some(game);
            app.ui.rooms.corpse_view.visible_parts = 3;
            app.ui.rooms.corpse_view.chain = 4;
        });
    }
}
