//! Headless UI integration & Dark/Light visual QA tests for Unified Local Canvases:
//! - Home Hub Solo Drawing (`Local · Infinite Zoom`, `Open Canvases`, `Fixed Studio`, `Resume Studio`)
//! - Signed-out Local Canvases creation, drawing, real 160×100 thumbnails, HUD (no Share/peers/recovery)
//! - `[ Local | Shared ]` Canvas Gallery tab switching + mid-stroke safety guard
//! - Local Folders isolated from Shared Folders, Trash Restore & Permanent Delete confirmation
//! - `Copy to Local` into a chosen/new Local Folder (from Shared card menu and right-dock `Canvas options`)
//! - Moving copied Local Canvases between Local Folders
//! - Dark & Light headless `wgpu` full-window screenshots (`1280×720`)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Modifiers, PointerButton, Pos2, Rect, Vec2, vec2};
use egui_kittest::kittest::Queryable;
use photocraft_engine::Session;
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::CanvasSummary,
};
use photocraft_engine::worlds::{Account, Canvas, Viewer, WorldMode};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{FolderView, WorldDockTab};
use photocraft_ui_egui::theme::ThemeKind;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type LocalHarness = egui_kittest::Harness<'static, PhotocraftApp>;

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

fn viewport_rect(size: Vec2) -> Rect {
    Rect::from_min_size(Pos2::ZERO, size)
}

fn build_harness(size: Vec2, wgpu: bool, theme: ThemeKind, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> LocalHarness {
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
        app.ui.theme = theme;
        app.ui.komaphone.home_gallery_requested = true;
        app.session.prefs.edit(|prefs| {
            prefs.interface.language = "en".into();
            if theme == ThemeKind::ProLight {
                prefs.interface.appearance_mode = photocraft_engine::prefs::AppearanceMode::Light;
                prefs.interface.light_theme = photocraft_engine::prefs::LightTheme::ProLight;
                prefs.interface.theme = photocraft_engine::prefs::Theme::ProLight;
            } else {
                prefs.interface.appearance_mode = photocraft_engine::prefs::AppearanceMode::Dark;
                prefs.interface.dark_theme = photocraft_engine::prefs::DarkTheme::ProMedium;
                prefs.interface.theme = photocraft_engine::prefs::Theme::ProMedium;
            }
        });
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

fn pointer_btn(harness: &mut LocalHarness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut LocalHarness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn require_rect(ctx: &egui::Context, size: Vec2, id: &str) -> Rect {
    let rect = komaphone_workspace::control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    assert!(viewport_rect(size).expand(0.5).contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    assert!(rect.width() > 4.0 && rect.height() > 4.0, "control `{id}` collapsed at {size:?}: {rect:?}");
    rect
}

fn click_control(harness: &mut LocalHarness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.run_steps(4);
}

fn wait_until(harness: &mut LocalHarness, label: &str, timeout: Duration, mut pred: impl FnMut(&PhotocraftApp) -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        harness.run_steps(2);
        if pred(harness.state()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    panic!("timed out waiting for `{label}`");
}

fn draw_local_stroke(harness: &mut LocalHarness, size: Vec2, y_frac: f32) {
    let canvas_rect = require_rect(&harness.ctx, size, "world.drawing");
    let start = Pos2::new(canvas_rect.left() + canvas_rect.width() * 0.25, canvas_rect.top() + canvas_rect.height() * y_frac);
    let mid = Pos2::new(canvas_rect.center().x, canvas_rect.top() + canvas_rect.height() * (y_frac - 0.08));
    let end = Pos2::new(canvas_rect.left() + canvas_rect.width() * 0.75, canvas_rect.top() + canvas_rect.height() * (y_frac + 0.06));
    pointer_btn(harness, start, PointerButton::Primary, true, Modifiers::NONE);
    harness.event(Event::PointerMoved(mid));
    harness.step();
    harness.event(Event::PointerMoved(end));
    harness.step();
    pointer_btn(harness, end, PointerButton::Primary, false, Modifiers::NONE);
    harness.run_steps(4);
}

type StrokeSpec<'a> = (&'a [[f64; 2]], f64, [f32; 4]);

fn make_art_world(canvas: CanvasId, owner: OwnerId, device: WorldDeviceId, name: &str, palette_idx: usize) -> (CanvasSummary, Arc<WorldState>) {
    let palettes: [([f32; 4], [f32; 4], [f32; 4]); 6] = [
        ([0.90, 0.38, 0.28, 1.0], [0.96, 0.78, 0.34, 1.0], [0.24, 0.44, 0.68, 1.0]),
        ([0.22, 0.64, 0.52, 1.0], [0.42, 0.76, 0.46, 1.0], [0.16, 0.32, 0.44, 1.0]),
        ([0.38, 0.46, 0.84, 1.0], [0.72, 0.46, 0.78, 1.0], [0.94, 0.66, 0.48, 1.0]),
        ([0.78, 0.54, 0.26, 1.0], [0.48, 0.62, 0.34, 1.0], [0.32, 0.24, 0.20, 1.0]),
        ([0.84, 0.32, 0.54, 1.0], [0.96, 0.64, 0.44, 1.0], [0.30, 0.28, 0.56, 1.0]),
        ([0.20, 0.54, 0.74, 1.0], [0.56, 0.80, 0.88, 1.0], [0.92, 0.50, 0.36, 1.0]),
    ];
    let (c0, c1, c2) = palettes[palette_idx % palettes.len()];
    let mut world = WorldState::new(canvas, owner, name.into()).expect("world");
    let specs: [StrokeSpec<'_>; 3] = [
        (&[[-320.0, -50.0], [320.0, -50.0]], 220.0, c0),
        (&[[-280.0, 80.0], [-40.0, 20.0], [280.0, 65.0]], 130.0, c1),
        (&[[-160.0, 45.0], [0.0, -90.0], [160.0, 45.0]], 42.0, c2),
    ];
    for (idx, (pts, width, rgba)) in specs.into_iter().enumerate() {
        let rev = world.revision + 1;
        let seq = world.next_sequence(device).expect("seq");
        let stroke = Stroke {
            id: StrokeId::new(&hex32(0x7100 + (palette_idx as u128) * 16 + idx as u128)).expect("sid"),
            canvas,
            owner,
            revision: 0,
            anchor: RegionKey::default(),
            points: pts.to_vec(),
            width,
            color: Srgba { rgba },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };
        let op = AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex32(0x8100 + (palette_idx as u128) * 16 + idx as u128)).expect("oid"),
                canvas,
                author: owner,
                device,
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke },
            },
        };
        world.apply(&op).expect("apply stroke");
    }
    let summary = CanvasSummary {
        canvas,
        owner,
        name: name.into(),
        initial_name: name.into(),
        revision: world.revision,
        epoch: 1,
        updated_ms: 1_795_200_000_000 + (palette_idx as u64) * 1000,
        import_origin: None,
    };
    (summary, Arc::new(world))
}

#[test]
fn home_hub_solo_drawing_opens_local_canvases_signed_out_and_keeps_fixed_studio() {
    let tmp = tempfile::tempdir().expect("local worlds dir");
    let local_dir = tmp.path().join("local-worlds");
    let projects_dir = tmp.path().join("projects");
    let size = vec2(1280.0, 720.0);

    let mut harness = build_harness(size, false, ThemeKind::ProMedium, move |app| {
        app.session.enable_local_projects(projects_dir, Default::default()).expect("enable local projects");
        app.session.enable_local_worlds(local_dir).expect("enable local worlds");
        komaphone_workspace::open_home(app);
    });

    // Signed out on Home Hub: verify Card 1/2/3 buttons exist without overlap.
    assert!(harness.state().session.worlds.account.is_none());
    let local_btn = require_rect(&harness.ctx, size, "home.localWorlds");
    let fixed_btn = require_rect(&harness.ctx, size, "home.new");
    let shared_btn = require_rect(&harness.ctx, size, "home.worlds");
    let room_btn = require_rect(&harness.ctx, size, "home.room");
    assert!(!local_btn.intersects(fixed_btn), "Open Canvases and Fixed Studio must not overlap: {local_btn:?} vs {fixed_btn:?}");
    assert!(!local_btn.intersects(shared_btn), "Card 2 and Card 3 buttons must not overlap");
    assert!(!room_btn.intersects(shared_btn), "Card 1 and Card 2 buttons must not overlap");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.resume").is_none(), "Resume Studio hidden before any fixed document is open");

    // Clicking Fixed Studio (`home.new`) creates a fixed raster studio document while signed out.
    click_control(&mut harness, size, "home.new");
    assert!(!harness.state().ui.komaphone.home_open);
    assert!(!harness.state().ui.world.open);
    assert!(harness.state().session.active().is_some(), "Fixed Studio must create a fixed raster document");

    // Returning Home shows `Resume Studio` alongside `Open Canvases` and `Fixed Studio` without overlap.
    click_control(&mut harness, size, "workspace.home");
    let local_btn = require_rect(&harness.ctx, size, "home.localWorlds");
    let fixed_btn = require_rect(&harness.ctx, size, "home.new");
    let resume_btn = require_rect(&harness.ctx, size, "home.resume");
    assert!(!local_btn.intersects(fixed_btn) && !local_btn.intersects(resume_btn) && !fixed_btn.intersects(resume_btn));

    // Clicking `Open Canvases` (`home.localWorlds`) enters Canvases directly in `WorldMode::Local` while signed out.
    click_control(&mut harness, size, "home.localWorlds");
    assert!(harness.state().ui.world.open);
    assert!(!harness.state().ui.komaphone.home_open);
    assert_eq!(harness.state().session.worlds.mode, WorldMode::Local);
    assert!(harness.state().session.worlds.account.is_none(), "Local Canvases must not require Google sign-in");
    assert!(harness.state().session.worlds.ready());

    // Local HUD shows `Local · Saved on PC`, no `Share` button, no peers, no sign-in wall.
    require_rect(&harness.ctx, size, "world.localStatus");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.share").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.peers").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.disconnected.signIn").is_none());

    let inspected = control::inspect(harness.state(), &harness.ctx);
    assert_eq!(inspected["world"]["mode"], json!("local"));
    assert!(inspected["roomControls"].get("world.localStatus").is_some());
    assert!(inspected["roomControls"].get("world.share").is_none());
}

#[test]
fn local_gallery_tabs_folders_thumbnails_hud_and_trash_purge() {
    let tmp = tempfile::tempdir().expect("local worlds dir");
    let local_dir = tmp.path().join("local-worlds");
    let size = vec2(1280.0, 720.0);

    let mut harness = build_harness(size, false, ThemeKind::ProMedium, move |app| {
        app.session.enable_local_worlds(local_dir).expect("enable local worlds");
        photocraft_ui_egui::komaphone_world::open_local(app);
    });

    assert_eq!(harness.state().session.worlds.mode, WorldMode::Local);
    let local_profile = harness.state().session.worlds.local_account.as_ref().expect("local account").profile;

    // 1. Create two real Local Canvases while 100% signed out.
    let out_a = harness.state_mut().run("komaphone.world.create", json!({ "name": "Mountain Sketch" })).expect("create local A");
    let cid_a = CanvasId::new(out_a["canvas"].as_str().expect("cid A")).expect("valid cid A");
    wait_until(&mut harness, "local canvas A active", Duration::from_secs(5), |app| app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid_a));

    // Draw a real stroke on Mountain Sketch and wait for SQLite commit + real 160x100 thumbnail.
    draw_local_stroke(&mut harness, size, 0.50);
    wait_until(&mut harness, "local stroke committed", Duration::from_secs(5), |app| {
        app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid_a && a.canonical.revision >= 1 && !a.canonical.strokes.is_empty())
    });
    let thumb_deadline = Instant::now() + Duration::from_secs(5);
    let mut got_thumb = false;
    while Instant::now() < thumb_deadline {
        harness.run_steps(2);
        if harness.state_mut().session.world_thumbnail(cid_a).ok().flatten().is_some() {
            got_thumb = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(got_thumb, "Local canvas must generate a real cached thumbnail");

    // 2. Verify Local HUD & Right Dock hide all multiplayer-only controls.
    require_rect(&harness.ctx, size, "world.localStatus");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.share").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.peers").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.peerLabels").is_none());

    click_control(&mut harness, size, "world.dock.tab.world");
    assert_eq!(harness.state().ui.world.active_drawer, WorldDockTab::World);
    require_rect(&harness.ctx, size, "world.section.bookmarks");
    require_rect(&harness.ctx, size, "world.section.review");
    require_rect(&harness.ctx, size, "world.section.tours");
    require_rect(&harness.ctx, size, "world.section.export");
    require_rect(&harness.ctx, size, "world.section.canvas");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.section.media").is_none(), "Placed media must be hidden in Local mode");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.section.recovery").is_none(), "Saved edits recovery must be hidden in Local mode");

    click_control(&mut harness, size, "world.section.canvas");
    require_rect(&harness.ctx, size, "world.rename");
    require_rect(&harness.ctx, size, "komaphone.world.rename");
    require_rect(&harness.ctx, size, "komaphone.world.delete");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.dock.openShare").is_none(), "Share & Members must be hidden in Local mode");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.world.copyToLocal").is_none(), "Copy to Local must be hidden in Local mode");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.section.recovery").is_none());

    // Create second Local Canvas for Trash Restore + Purge test.
    let out_b = harness.state_mut().run("komaphone.world.create", json!({ "name": "Draft To Purge" })).expect("create local B");
    let cid_b = CanvasId::new(out_b["canvas"].as_str().expect("cid B")).expect("valid cid B");
    wait_until(&mut harness, "local canvas B active", Duration::from_secs(5), |app| app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid_b));

    // 3. Open Canvas Gallery -> verify `[ Local | Shared ]` tabs, folders, and no cloud Join section.
    click_control(&mut harness, size, "world.canvasMenu");
    assert!(harness.state().ui.world.canvas_gallery_open);
    require_rect(&harness.ctx, size, "world.gallery.mode.local");
    require_rect(&harness.ctx, size, "world.gallery.mode.shared");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.section.accept").is_none(), "Cloud Join by invite code must be hidden in Local tab");

    let sketchbooks = harness.state_mut().ui.world.folders.create_folder(local_profile, "Sketchbooks").expect("local folder");
    let live_ids: Vec<CanvasId> = harness.state().session.worlds.items.iter().map(|i| i.canvas).collect();
    harness.state_mut().ui.world.folders.assign_canvas(local_profile, cid_a, Some(&sketchbooks.id), &live_ids).expect("assign A");
    harness.run_steps(4);
    require_rect(&harness.ctx, size, &format!("world.folder.card.{}", sketchbooks.id));
    require_rect(&harness.ctx, size, &format!("world.open.{}", cid_b.as_str()));

    // 4. Switch `[ Local | Shared ]` tab to Shared (signed out -> Sign in with Google), then switch back to Local.
    click_control(&mut harness, size, "world.gallery.mode.shared");
    assert_eq!(harness.state().session.worlds.mode, WorldMode::Shared);
    assert!(harness.state().ui.world.canvas_gallery_open, "Gallery must stay open across Local/Shared tab switch");
    require_rect(&harness.ctx, size, "world.disconnected.signIn");

    click_control(&mut harness, size, "world.gallery.mode.local");
    assert_eq!(harness.state().session.worlds.mode, WorldMode::Local);
    assert!(harness.state().ui.world.canvas_gallery_open);
    wait_until(&mut harness, "local catalog reloaded", Duration::from_secs(5), |app| app.session.worlds.items.len() >= 2);
    require_rect(&harness.ctx, size, &format!("world.folder.card.{}", sketchbooks.id));

    // 5. Mid-stroke safety guard: switching tabs is blocked while a stroke gesture is active.
    click_control(&mut harness, size, "world.canvasGallery.close");
    harness.state_mut().run("komaphone.world.open", json!({ "canvas": cid_b })).expect("reopen B");
    wait_until(&mut harness, "reopen B", Duration::from_secs(5), |app| app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid_b));
    let draw_rect = require_rect(&harness.ctx, size, "world.drawing");
    pointer_btn(&mut harness, draw_rect.center(), PointerButton::Primary, true, Modifiers::NONE);
    assert!(harness.state().ui.world.unfinished(), "active stroke must mark unfinished");
    harness.state_mut().ui.world.canvas_gallery_open = true;
    harness.run_steps(3);
    click_control(&mut harness, size, "world.gallery.mode.shared");
    assert_eq!(harness.state().session.worlds.mode, WorldMode::Local, "mid-stroke guard must block tab switch");
    harness.state_mut().ui.world.canvas_gallery_open = false;
    pointer_btn(&mut harness, draw_rect.center() + vec2(30.0, 10.0), PointerButton::Primary, false, Modifiers::NONE);
    wait_until(&mut harness, "stroke finished", Duration::from_secs(5), |app| !app.ui.world.unfinished());

    // 6. Move `Draft To Purge` to Trash -> Restore -> Trash again -> Permanent Delete confirmation.
    let epoch_b = harness.state().session.worlds.active.as_ref().expect("active B").info.epoch;
    harness.state_mut().run("komaphone.world.delete", json!({ "canvas": cid_b, "expected_epoch": epoch_b })).expect("trash B");
    wait_until(&mut harness, "B moved to trash", Duration::from_secs(5), |app| app.session.worlds.trash.iter().any(|t| t.canvas == cid_b));

    // Open Gallery, expand Trash (waiting for CollapsingHeader animation), click Restore.
    click_control(&mut harness, size, "world.canvasMenu");
    click_control(&mut harness, size, "world.section.trash");
    harness.run_steps(12);
    require_rect(&harness.ctx, size, &format!("world.undelete.{}", cid_b.as_str()));
    require_rect(&harness.ctx, size, &format!("world.purge.{}", cid_b.as_str()));
    click_control(&mut harness, size, &format!("world.undelete.{}", cid_b.as_str()));
    wait_until(&mut harness, "B restored from trash", Duration::from_secs(5), |app| {
        app.session.worlds.items.iter().any(|i| i.canvas == cid_b) && !app.session.worlds.trash.iter().any(|t| t.canvas == cid_b)
    });

    // Trash B again, then test Purge Cancel + Purge Confirm.
    harness.state_mut().run("komaphone.world.open", json!({ "canvas": cid_b })).expect("open B again");
    wait_until(&mut harness, "B active again", Duration::from_secs(5), |app| app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid_b));
    let epoch_b2 = harness.state().session.worlds.active.as_ref().expect("active B").info.epoch;
    harness.state_mut().run("komaphone.world.delete", json!({ "canvas": cid_b, "expected_epoch": epoch_b2 })).expect("trash B again");
    wait_until(&mut harness, "B back in trash", Duration::from_secs(5), |app| app.session.worlds.trash.iter().any(|t| t.canvas == cid_b));

    harness.state_mut().ui.world.canvas_gallery_open = true;
    harness.run_steps(12);
    click_control(&mut harness, size, &format!("world.purge.{}", cid_b.as_str()));
    require_rect(&harness.ctx, size, "world.purgeConfirm.confirm");
    require_rect(&harness.ctx, size, "world.purgeConfirm.cancel");
    click_control(&mut harness, size, "world.purgeConfirm.cancel");
    assert!(harness.state().session.worlds.trash.iter().any(|t| t.canvas == cid_b), "Cancel must keep trashed canvas");

    click_control(&mut harness, size, &format!("world.purge.{}", cid_b.as_str()));
    click_control(&mut harness, size, "world.purgeConfirm.confirm");
    wait_until(&mut harness, "B permanently purged", Duration::from_secs(5), |app| {
        !app.session.worlds.trash.iter().any(|t| t.canvas == cid_b) && !app.session.worlds.items.iter().any(|i| i.canvas == cid_b)
    });
}

#[test]
fn copy_to_local_from_shared_card_and_dock_files_into_local_folder_and_moves_between_folders() {
    let tmp = tempfile::tempdir().expect("temp worlds dir");
    let local_dir = tmp.path().join("local-worlds");
    let worlds_db = tmp.path().join("shared-worlds.sqlite");
    let size = vec2(1280.0, 720.0);

    let shared_owner = OwnerId::new(&hex32(0x1111)).expect("shared owner");
    let shared_device = WorldDeviceId::new(&hex32(0x2222)).expect("shared device");
    let cid_shared = CanvasId::new(&hex32(0xC101)).expect("shared cid");
    let (summary_shared, world_shared) = make_art_world(cid_shared, shared_owner, shared_device, "Shared Mural A", 0);

    let mut harness = build_harness(size, false, ThemeKind::ProMedium, move |app| {
        app.session.enable_worlds(worlds_db, Default::default()).expect("enable shared worlds");
        app.session.enable_local_worlds(local_dir).expect("enable local worlds");
        app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: shared_owner, device: shared_device });
        app.session.worlds.items = vec![summary_shared.clone()];
        app.session.worlds.active = Some(Canvas {
            viewer: Viewer { camera: coordinates::home(cid_shared), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            info: summary_shared,
            canonical: Arc::clone(&world_shared),
            display: world_shared,
            pending: 0,
            notice: None,
        });
        app.ui.komaphone.home_open = false;
        app.ui.komaphone.studio_mode = true;
        app.ui.world.open = true;
        app.ui.world.sidebar_collapsed = false;
    });

    let local_profile = harness.state().session.worlds.local_account.as_ref().expect("local account").profile;
    assert_ne!(local_profile, shared_owner, "Local profile must stay separate from Shared profile");

    // Create distinct folders under Shared vs Local accounts.
    let shared_team = harness.state_mut().ui.world.folders.create_folder(shared_owner, "Team Projects").expect("shared folder");
    let local_backups = harness.state_mut().ui.world.folders.create_folder(local_profile, "Backups").expect("local backups");
    let local_favorites = harness.state_mut().ui.world.folders.create_folder(local_profile, "Favorites").expect("local favorites");
    harness.state_mut().ui.world.folders.assign_canvas(shared_owner, cid_shared, Some(&shared_team.id), &[cid_shared]).expect("assign shared");

    // 1. Copy to Local directly into Local folder "Backups" from the Shared Canvas card's popup menu.
    click_control(&mut harness, size, "world.canvasMenu");
    assert!(harness.state().ui.world.canvas_gallery_open);
    click_control(&mut harness, size, "world.folder.tab.all");
    click_control(&mut harness, size, &format!("world.card.folder.{}", cid_shared.as_str()));

    let target_btn = format!("world.card.copyToLocal.{}.folder.{}", cid_shared.as_str(), local_backups.id);
    let unfiled_btn = format!("world.card.copyToLocal.{}.unfiled", cid_shared.as_str());
    let new_folder_btn = format!("world.card.copyToLocal.{}.newFolder", cid_shared.as_str());
    require_rect(&harness.ctx, size, &unfiled_btn);
    require_rect(&harness.ctx, size, &new_folder_btn);
    click_control(&mut harness, size, &target_btn);
    assert!(
        komaphone_workspace::control_rect(&harness.ctx, &unfiled_btn).is_none()
            && komaphone_workspace::control_rect(&harness.ctx, &target_btn).is_none()
            && komaphone_workspace::control_rect(&harness.ctx, &new_folder_btn).is_none(),
        "Copy to Local popup hit-rects must be cleared once the popup closes"
    );

    wait_until(&mut harness, "card copyToLocal finished", Duration::from_secs(10), |app| {
        app.session.worlds.copy_to_local.as_ref().is_some_and(|s| !s.busy && s.done.is_some())
    });
    harness.run_steps(4);
    let copied_id_1 = harness.state().session.worlds.copy_to_local.as_ref().and_then(|s| s.done.as_ref()).expect("copy 1 done").local_canvas;
    assert_eq!(
        harness.state().ui.world.folders.folder_id_for_canvas(local_profile, copied_id_1),
        Some(local_backups.id.as_str()),
        "Copied canvas must be auto-filed into chosen Local folder Backups"
    );

    // Click `Open in Local` on the completion banner -> switches to Local mode, opens copied canvas, keeps artwork.
    click_control(&mut harness, size, "world.copyToLocal.openLocal");
    assert_eq!(harness.state().session.worlds.mode, WorldMode::Local);
    assert!(!harness.state().ui.world.canvas_gallery_open);
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::Folder(local_backups.id.clone()));
    wait_until(&mut harness, "copied local canvas open", Duration::from_secs(5), |app| {
        app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == copied_id_1 && a.canonical.strokes.len() == 3)
    });

    // Move copied Local Canvas between Local Folders (`Backups` -> `Favorites`) and verify Shared folder isolation.
    let local_live: Vec<CanvasId> = harness.state().session.worlds.items.iter().map(|i| i.canvas).collect();
    harness.state_mut().ui.world.folders.assign_canvas(local_profile, copied_id_1, Some(&local_favorites.id), &local_live).expect("move to Favorites");
    assert_eq!(harness.state().ui.world.folders.folder_id_for_canvas(local_profile, copied_id_1), Some(local_favorites.id.as_str()));
    assert_eq!(
        harness.state().ui.world.folders.folder_id_for_canvas(shared_owner, cid_shared),
        Some(shared_team.id.as_str()),
        "Shared folder assignments must stay isolated from Local folder edits"
    );

    // 2. Switch back to Shared mode and test `Copy to Local` from `Canvas options` in the right dock into a chosen Local Folder.
    harness.state_mut().run("komaphone.world.mode", json!({ "mode": "shared" })).expect("switch back to shared");
    let (s2, w2) = make_art_world(cid_shared, shared_owner, shared_device, "Shared Mural A", 0);
    {
        let st = harness.state_mut();
        st.session.worlds.items = vec![s2.clone()];
        st.session.worlds.active = Some(Canvas {
            viewer: Viewer { camera: coordinates::home(cid_shared), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            info: s2,
            canonical: Arc::clone(&w2),
            display: w2,
            pending: 0,
            notice: None,
        });
    }
    harness.run_steps(4);
    click_control(&mut harness, size, "world.dock.tab.world");
    click_control(&mut harness, size, "world.section.canvas");
    require_rect(&harness.ctx, size, "world.canvas.copyLocalFolder");
    require_rect(&harness.ctx, size, "komaphone.world.copyToLocal");

    // Select Local folder target "Favorites" via the real dock ComboBox and click `Copy to Local`.
    click_control(&mut harness, size, "world.canvas.copyLocalFolder");
    harness.get_by_label("Favorites").click();
    harness.run_steps(4);
    click_control(&mut harness, size, "komaphone.world.copyToLocal");
    wait_until(&mut harness, "dock copyToLocal finished", Duration::from_secs(10), |app| {
        app.session.worlds.copy_to_local.as_ref().is_some_and(|s| !s.busy && s.done.is_some())
    });
    harness.run_steps(4);
    let copied_id_2 = harness.state().session.worlds.copy_to_local.as_ref().and_then(|s| s.done.as_ref()).expect("copy 2 done").local_canvas;
    assert_ne!(copied_id_2, copied_id_1);
    assert_eq!(
        harness.state().ui.world.folders.folder_id_for_canvas(local_profile, copied_id_2),
        Some(local_favorites.id.as_str()),
        "Dock Copy to Local must auto-file into selected Local folder Favorites"
    );
    require_rect(&harness.ctx, size, "world.copyToLocal.openLocal");
}

fn render_home_screenshot(out_dir: &Path, filename: &str, size: Vec2, theme: ThemeKind) {
    let tmp = tempfile::tempdir().expect("home local dir");
    let local_dir = tmp.path().join("local-worlds");
    let projects_dir = tmp.path().join("projects");
    let mut harness = build_harness(size, true, theme, move |app| {
        app.session.enable_local_projects(projects_dir, Default::default()).expect("enable local projects");
        app.session.enable_local_worlds(local_dir).expect("enable local worlds");
        let _ = app.run("komaphone.project.new", json!({ "name": "Studio Study" }));
        komaphone_workspace::open_home(app);
    });
    harness.run_steps(6);
    assert!(komaphone_workspace::is_home_active(harness.state()), "Home Hub screenshot must show Home Hub");
    let img = harness.render().expect("wgpu render home hub");
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

fn commit_local_art_strokes(harness: &mut LocalHarness, cid: CanvasId, palette_idx: usize) {
    let palettes: [([f32; 4], [f32; 4], [f32; 4]); 6] = [
        ([0.90, 0.38, 0.28, 1.0], [0.96, 0.78, 0.34, 1.0], [0.24, 0.44, 0.68, 1.0]),
        ([0.22, 0.64, 0.52, 1.0], [0.42, 0.76, 0.46, 1.0], [0.16, 0.32, 0.44, 1.0]),
        ([0.38, 0.46, 0.84, 1.0], [0.72, 0.46, 0.78, 1.0], [0.94, 0.66, 0.48, 1.0]),
        ([0.78, 0.54, 0.26, 1.0], [0.48, 0.62, 0.34, 1.0], [0.32, 0.24, 0.20, 1.0]),
        ([0.84, 0.32, 0.54, 1.0], [0.96, 0.64, 0.44, 1.0], [0.30, 0.28, 0.56, 1.0]),
        ([0.20, 0.54, 0.74, 1.0], [0.56, 0.80, 0.88, 1.0], [0.92, 0.50, 0.36, 1.0]),
    ];
    let (c0, c1, c2) = palettes[palette_idx % palettes.len()];
    let specs: [StrokeSpec<'_>; 3] = [
        (&[[-320.0, -50.0], [320.0, -50.0]], 220.0, c0),
        (&[[-280.0, 80.0], [-40.0, 20.0], [280.0, 65.0]], 130.0, c1),
        (&[[-160.0, 45.0], [0.0, -90.0], [160.0, 45.0]], 42.0, c2),
    ];
    for (idx, (pts, width, rgba)) in specs.into_iter().enumerate() {
        let sid = StrokeId::new(&hex32(0x9100 + (palette_idx as u128) * 16 + idx as u128)).expect("sid");
        harness
            .state_mut()
            .run(
                "komaphone.world.stroke",
                json!({
                    "id": sid,
                    "canvas": cid,
                    "anchor": RegionKey::default(),
                    "points": pts,
                    "width": width,
                    "color": Srgba { rgba },
                    "erase": false,
                    "layer": 0,
                    "preserve_alpha": false,
                }),
            )
            .expect("commit local stroke");
    }
    wait_until(harness, "local strokes committed", Duration::from_secs(5), |app| {
        app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid && a.canonical.revision >= 3 && a.canonical.strokes.len() >= 3)
    });
}

fn populate_local_visual_fixture(harness: &mut LocalHarness, size: Vec2) -> (OwnerId, Vec<CanvasId>) {
    let local_profile = harness.state().session.worlds.local_account.as_ref().expect("local account").profile;
    let names = ["Sunset Valley", "Character Sheet", "Dungeon Map", "Botanical Study", "Daily Warmup"];
    let mut cids = Vec::with_capacity(names.len());
    for (idx, name) in names.iter().enumerate() {
        let out = harness.state_mut().run("komaphone.world.create", json!({ "name": name })).expect("create local canvas");
        let cid = CanvasId::new(out["canvas"].as_str().expect("cid")).expect("valid cid");
        wait_until(harness, "local canvas active", Duration::from_secs(5), |app| app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cid));
        commit_local_art_strokes(harness, cid, idx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            harness.run_steps(2);
            if harness.state_mut().session.world_thumbnail(cid).ok().flatten().is_some_and(|t| t.revision >= 3) {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        cids.push(cid);
    }

    // Re-open first canvas with persisted Local artwork for active-drawing view.
    harness.state_mut().run("komaphone.world.open", json!({ "canvas": cids[0] })).expect("reopen Sunset Valley");
    wait_until(harness, "Sunset Valley active", Duration::from_secs(5), |app| {
        app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == cids[0] && a.canonical.strokes.len() >= 3)
    });
    harness.state_mut().run("komaphone.world.list", json!({})).expect("refresh local list");
    wait_until(harness, "local catalog synced", Duration::from_secs(5), |app| {
        app.session.worlds.items.len() >= names.len() && app.session.worlds.items.iter().all(|i| i.revision >= 3)
    });

    let sketchbooks = harness.state_mut().ui.world.folders.create_folder(local_profile, "Sketchbooks").expect("sketchbooks");
    let maps = harness.state_mut().ui.world.folders.create_folder(local_profile, "D&D Maps").expect("maps");
    harness.state_mut().ui.world.folders.assign_canvas(local_profile, cids[0], Some(&sketchbooks.id), &cids).expect("a0");
    harness.state_mut().ui.world.folders.assign_canvas(local_profile, cids[1], Some(&sketchbooks.id), &cids).expect("a1");
    harness.state_mut().ui.world.folders.assign_canvas(local_profile, cids[3], Some(&sketchbooks.id), &cids).expect("a3");
    harness.state_mut().ui.world.folders.assign_canvas(local_profile, cids[2], Some(&maps.id), &cids).expect("a2");
    harness.state_mut().ui.world.message = None;
    harness.state_mut().session.worlds.error = None;
    harness.run_steps(6);
    let _ = size;
    (local_profile, cids)
}

fn render_local_workspace_screenshot(out_dir: &Path, filename: &str, size: Vec2, theme: ThemeKind, gallery_open: bool) {
    let tmp = tempfile::tempdir().expect("local visual dir");
    let local_dir = tmp.path().join("local-worlds");
    let mut harness = build_harness(size, true, theme, move |app| {
        app.session.enable_local_worlds(local_dir).expect("enable local worlds");
        photocraft_ui_egui::komaphone_world::open_local(app);
    });
    populate_local_visual_fixture(&mut harness, size);
    harness.state_mut().ui.world.canvas_gallery_open = gallery_open;
    if gallery_open {
        harness.state_mut().ui.world.folder_ui.view = FolderView::Browse;
    } else {
        harness.state_mut().ui.world.active_drawer = WorldDockTab::Draw;
        harness.state_mut().ui.world.sidebar_collapsed = false;
    }
    harness.state_mut().ui.world.message = None;
    harness.state_mut().session.worlds.error = None;
    harness.run_steps(8);
    let img = harness.render().expect("wgpu render local workspace");
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn local_canvases_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_LOCAL_CANVASES_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");
    let size = vec2(1280.0, 720.0);

    // 1 & 2. Home Hub (Dark & Light) showing Solo Drawing (`Local · Infinite Zoom`, `Open Canvases`, `Fixed Studio`, `Resume Studio`).
    render_home_screenshot(&out_dir, "01-dark-home-hub.png", size, ThemeKind::ProMedium);
    render_home_screenshot(&out_dir, "02-light-home-hub.png", size, ThemeKind::ProLight);

    // 3 & 4. Local Canvas active drawing (Dark & Light) with `Local · Saved on PC` HUD, artwork, left rail, and right dock.
    render_local_workspace_screenshot(&out_dir, "03-dark-local-canvas-active.png", size, ThemeKind::ProMedium, false);
    render_local_workspace_screenshot(&out_dir, "04-light-local-canvas-active.png", size, ThemeKind::ProLight, false);

    // 5 & 6. Local Canvas Gallery (Dark & Light) with `[ Local | Shared ]` segmented tabs, Local Folders, and artwork thumbnails.
    render_local_workspace_screenshot(&out_dir, "05-dark-local-gallery.png", size, ThemeKind::ProMedium, true);
    render_local_workspace_screenshot(&out_dir, "06-light-local-gallery.png", size, ThemeKind::ProLight, true);
}
