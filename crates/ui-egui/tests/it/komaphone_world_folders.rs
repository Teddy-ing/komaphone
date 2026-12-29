//! Headless UI integration & visual QA tests for Shared Canvas Folders
//! (inline create, browse 2×2 mini-mosaic cards, flat All view with badges,
//! per-card move popup, inside-folder Add/Rename/Delete, Escape handling,
//! auto-filing newly created canvases, preferences persistence, account isolation,
//! right-dock folder picker, and Dark/Light offscreen wgpu screenshots).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Vec2, vec2};
use photocraft_engine::Session;
use photocraft_engine::scene::{
    CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, WorldOp, WorldState},
    world_protocol::CanvasSummary,
};
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{FolderView, WorldDockTab, WorldFoldersStore};
use photocraft_ui_egui::theme::ThemeKind;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type FolderHarness = egui_kittest::Harness<'static, PhotocraftApp>;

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

fn build_harness(size: Vec2, wgpu: bool, theme: ThemeKind, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> FolderHarness {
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

fn pointer_btn(harness: &mut FolderHarness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut FolderHarness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn require_rect(ctx: &egui::Context, size: Vec2, id: &str) -> Rect {
    let rect = komaphone_workspace::control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    assert!(viewport_rect(size).expand(0.5).contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    assert!(rect.width() > 4.0 && rect.height() > 4.0, "control `{id}` collapsed at {size:?}: {rect:?}");
    rect
}

fn click_control(harness: &mut FolderHarness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.run_steps(4);
}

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
    let specs: [(&[[f64; 2]], f64, [f32; 4]); 3] = [
        (&[[-320.0, -50.0], [320.0, -50.0]], 220.0, c0),
        (&[[-280.0, 80.0], [-40.0, 20.0], [280.0, 65.0]], 130.0, c1),
        (&[[-160.0, 45.0], [0.0, -90.0], [160.0, 45.0]], 42.0, c2),
    ];
    for (idx, (pts, width, rgba)) in specs.into_iter().enumerate() {
        let rev = world.revision + 1;
        let seq = world.next_sequence(device).expect("seq");
        let stroke = Stroke {
            id: StrokeId::new(&hex32(0x7000 + (palette_idx as u128) * 16 + idx as u128)).expect("sid"),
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
                id: OpId::new(&hex32(0x8000 + (palette_idx as u128) * 16 + idx as u128)).expect("oid"),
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

fn setup_worlds_fixture(app: &mut PhotocraftApp) -> (OwnerId, Vec<(CanvasSummary, Arc<WorldState>)>) {
    let owner = OwnerId::new(&hex32(0x1001)).expect("owner");
    let device = WorldDeviceId::new(&hex32(0x2001)).expect("device");
    let names = ["Chapter 1 Panel", "Character Turnarounds", "World Overworld", "Tavern Map", "Daily Gesture Warmup", "Weekend Mural"];
    let worlds: Vec<(CanvasSummary, Arc<WorldState>)> =
        names.iter().enumerate().map(|(i, name)| make_art_world(CanvasId::new(&hex32(0xB100 + i as u128)).expect("cid"), owner, device, name, i)).collect();
    app.session.worlds.account = Some(Account { endpoint: DEFAULT_ENDPOINT.into(), profile: owner, device });
    app.session.worlds.items = worlds.iter().map(|(s, _)| s.clone()).collect();
    let (first_summary, first_world) = worlds[0].clone();
    app.session.worlds.active = Some(Canvas {
        viewer: Viewer { camera: coordinates::home(first_summary.canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        info: first_summary,
        canonical: Arc::clone(&first_world),
        display: first_world,
        pending: 0,
        notice: None,
    });
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = false;
    (owner, worlds)
}

#[test]
fn world_folders_create_browse_move_rename_delete_persist_and_isolate_accounts() {
    let size = vec2(1280.0, 720.0);
    let mut harness = build_harness(size, false, ThemeKind::ProMedium, |app| {
        setup_worlds_fixture(app);
    });
    let owner = harness.state().session.worlds.account.as_ref().expect("acct").profile;
    let cids: Vec<CanvasId> = harness.state().session.worlds.items.iter().map(|i| i.canvas).collect();
    assert_eq!(cids.len(), 6);

    // 1. Open Canvas Gallery -> with zero folders, `world.folders.new` is shown and no nav pills appear.
    click_control(&mut harness, size, "world.canvasMenu");
    assert!(harness.state().ui.world.canvas_gallery_open);
    require_rect(&harness.ctx, size, "world.folders.new");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.folder.tab.browse").is_none());

    // 2. Click `New folder`, verify Escape closes ONLY the inline creator (modal stays open!).
    click_control(&mut harness, size, "world.folders.new");
    assert!(harness.state().ui.world.folder_ui.creating);
    require_rect(&harness.ctx, size, "world.folders.createInput");
    require_rect(&harness.ctx, size, "world.folders.createConfirm");
    require_rect(&harness.ctx, size, "world.folders.createCancel");
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(!harness.state().ui.world.folder_ui.creating, "Escape must cancel inline folder creator");
    assert!(harness.state().ui.world.canvas_gallery_open, "Escape during inline create must NOT dismiss Canvas Gallery");

    // 3. Create "D&D Maps" via inline creator.
    click_control(&mut harness, size, "world.folders.new");
    harness.state_mut().ui.world.folder_ui.create_input = "D&D Maps".into();
    harness.run_steps(2);
    click_control(&mut harness, size, "world.folders.createConfirm");
    assert!(!harness.state().ui.world.folder_ui.creating);
    assert_eq!(harness.state().ui.world.folders.folders_for(owner).len(), 1);
    let dnd_id = harness.state().ui.world.folders.folders_for(owner)[0].id.clone();
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::Folder(dnd_id.clone()));
    require_rect(&harness.ctx, size, "world.folder.back");
    require_rect(&harness.ctx, size, "world.folder.addCanvases");
    require_rect(&harness.ctx, size, "world.folder.emptyAdd");
    require_rect(&harness.ctx, size, "world.folder.rename");
    require_rect(&harness.ctx, size, "world.folder.delete");

    // 4. Reject case-insensitive duplicate folder name cleanly, then create "Comics".
    click_control(&mut harness, size, "world.folders.new");
    harness.state_mut().ui.world.folder_ui.create_input = "d&d maps".into();
    harness.run_steps(2);
    click_control(&mut harness, size, "world.folders.createConfirm");
    assert!(harness.state().ui.world.folder_ui.creating, "duplicate folder name must remain in inline bar");
    assert!(harness.state().ui.world.folder_ui.error.as_deref().is_some_and(|e| e.contains("already exists")));

    harness.state_mut().ui.world.folder_ui.create_input = "Comics".into();
    harness.run_steps(2);
    click_control(&mut harness, size, "world.folders.createConfirm");
    assert_eq!(harness.state().ui.world.folders.folders_for(owner).len(), 2);
    let comics_id = harness.state().ui.world.folders.folders_for(owner).iter().find(|f| f.name == "Comics").expect("comics folder").id.clone();

    // 5. Assign canvases into folders and switch to Browse view -> verify non-overlapping folder cards + unfiled cards.
    {
        let st = harness.state_mut();
        st.ui.world.folders.assign_canvas(owner, cids[0], Some(&comics_id), &cids).expect("assign c0");
        st.ui.world.folders.assign_canvas(owner, cids[1], Some(&comics_id), &cids).expect("assign c1");
        st.ui.world.folders.assign_canvas(owner, cids[2], Some(&dnd_id), &cids).expect("assign c2");
        st.ui.world.folders.assign_canvas(owner, cids[3], Some(&dnd_id), &cids).expect("assign c3");
    }
    click_control(&mut harness, size, "world.folder.tab.browse");
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::Browse);
    let f_comics = require_rect(&harness.ctx, size, &format!("world.folder.card.{comics_id}"));
    let f_dnd = require_rect(&harness.ctx, size, &format!("world.folder.card.{dnd_id}"));
    assert!(!f_comics.intersects(f_dnd), "folder cards must not overlap");
    // Filed canvases should NOT appear loose in Browse; unfiled cids[4] & cids[5] MUST appear.
    assert!(komaphone_workspace::control_rect(&harness.ctx, &format!("world.open.{}", cids[0].as_str())).is_none());
    let u4 = require_rect(&harness.ctx, size, &format!("world.open.{}", cids[4].as_str()));
    let u5 = require_rect(&harness.ctx, size, &format!("world.open.{}", cids[5].as_str()));
    assert!(!u4.intersects(u5));
    assert!(!f_comics.intersects(u4));

    // 6. Clicking a canvas card's corner folder button must NOT close Canvas Gallery or open the canvas!
    let active_before = harness.state().session.worlds.active.as_ref().map(|a| a.info.canvas);
    click_control(&mut harness, size, &format!("world.card.folder.{}", cids[4].as_str()));
    assert!(harness.state().ui.world.canvas_gallery_open, "folder corner button must keep Canvas Gallery open");
    assert_eq!(harness.state().session.worlds.active.as_ref().map(|a| a.info.canvas), active_before);
    // Dismiss the popup with Escape (modal stays open).
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(harness.state().ui.world.canvas_gallery_open);

    // 7. Flat `All` view shows all 6 canvases simultaneously.
    click_control(&mut harness, size, "world.folder.tab.all");
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::All);
    for cid in &cids {
        require_rect(&harness.ctx, size, &format!("world.open.{}", cid.as_str()));
    }

    // 8. Click back to Browse, then click the Comics folder card -> shows ONLY Comics canvases (c0, c1).
    click_control(&mut harness, size, "world.folder.tab.browse");
    click_control(&mut harness, size, &format!("world.folder.card.{comics_id}"));
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::Folder(comics_id.clone()));
    require_rect(&harness.ctx, size, &format!("world.open.{}", cids[0].as_str()));
    require_rect(&harness.ctx, size, &format!("world.open.{}", cids[1].as_str()));
    assert!(komaphone_workspace::control_rect(&harness.ctx, &format!("world.open.{}", cids[2].as_str())).is_none());

    // 9. Rename "Comics" -> "Weekly Comics" inline.
    click_control(&mut harness, size, "world.folder.rename");
    require_rect(&harness.ctx, size, "world.folder.renameInput");
    harness.state_mut().ui.world.folder_ui.renaming = Some((comics_id.clone(), "Weekly Comics".into()));
    harness.run_steps(2);
    click_control(&mut harness, size, "world.folder.renameSave");
    assert_eq!(harness.state().ui.world.folders.folder_by_id(owner, &comics_id).map(|f| f.name.as_str()), Some("Weekly Comics"));
    assert_eq!(harness.state().ui.world.folders.folder_id_for_canvas(owner, cids[0]), Some(comics_id.as_str()));

    // 10. Delete "Weekly Comics": cancel keeps it, confirm deletes folder only and preserves its canvases!
    click_control(&mut harness, size, "world.folder.delete");
    require_rect(&harness.ctx, size, "world.folder.deleteConfirm");
    click_control(&mut harness, size, "world.folder.deleteCancel");
    assert!(harness.state().ui.world.folders.folder_by_id(owner, &comics_id).is_some());

    click_control(&mut harness, size, "world.folder.delete");
    click_control(&mut harness, size, "world.folder.deleteConfirm");
    assert!(harness.state().ui.world.folders.folder_by_id(owner, &comics_id).is_none());
    assert_eq!(harness.state().ui.world.folders.folder_id_for_canvas(owner, cids[0]), None);
    assert_eq!(harness.state().session.worlds.items.len(), 6, "deleting a folder must never delete canvases");
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::Browse);

    // 11. Verify control::inspect exposes folder metadata cleanly.
    let inspected = control::inspect(harness.state(), &harness.ctx);
    assert_eq!(inspected["world"]["folderCount"], json!(1));
    assert_eq!(inspected["world"]["folderView"], json!("browse"));

    // 12. Close gallery, check right-dock `Canvas options` folder ComboBox appears.
    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(!harness.state().ui.world.canvas_gallery_open);
    harness.state_mut().ui.world.active_drawer = WorldDockTab::World;
    harness.run_steps(4);
    click_control(&mut harness, size, "world.section.canvas");
    harness.run_steps(10);
    require_rect(&harness.ctx, size, "world.canvas.folder");

    // 13. Persistence round-trip via real `Services::load_prefs` (`PhotocraftApp::new` + `prefs_ui::load`).
    harness.run_steps(4);
    let raw = harness.state().session.prefs_to_json();
    assert!(raw.contains("worldFolders"), "komaphone_view must persist worldFolders automatically on frame: {raw}");
    assert!(raw.contains("D&D Maps"));

    let saved_copy = Rc::new(RefCell::new(raw));
    let reader = Rc::clone(&saved_copy);
    let app_reopen = PhotocraftApp::new(Session::new(), Services { load_prefs: Some(Box::new(move || Some(reader.borrow().clone()))), ..Services::default() });
    assert_eq!(app_reopen.ui.world.folders.folders_for(owner).len(), 1);
    assert_eq!(app_reopen.ui.world.folders.folders_for(owner)[0].name, "D&D Maps");
    assert_eq!(app_reopen.ui.world.folders.folder_id_for_canvas(owner, cids[2]), Some(dnd_id.as_str()));

    // Account switch: Bob sees zero folders and never sees Alice's folder names; switching back restores Alice's folders.
    let bob = OwnerId::new(&hex32(0x9999)).expect("bob");
    harness.state_mut().session.worlds.account.as_mut().expect("acct").profile = bob;
    harness.run_steps(4);
    assert!(harness.state().ui.world.folders.folders_for(bob).is_empty());
    assert_eq!(harness.state().ui.world.folder_ui.view, FolderView::Browse);

    harness.state_mut().session.worlds.account.as_mut().expect("acct").profile = owner;
    harness.run_steps(4);
    assert_eq!(harness.state().ui.world.folders.folders_for(owner).len(), 1);
    let _ = WorldFoldersStore::default();
}

fn render_folder_screenshot(
    out_dir: &Path,
    filename: &str,
    size: Vec2,
    theme: ThemeKind,
    after_init: impl FnOnce(&mut FolderHarness, OwnerId, &[CanvasId], &str, &str),
) {
    let tmp = tempfile::tempdir().expect("worlds tempdir");
    let worlds_db = tmp.path().join("worlds.sqlite");
    let mut harness = build_harness(size, true, theme, move |app| {
        app.session.enable_worlds(worlds_db, Default::default()).expect("enable worlds");
        let (owner, worlds) = setup_worlds_fixture(app);
        let cids: Vec<CanvasId> = worlds.iter().map(|(s, _)| s.canvas).collect();
        let comics = app.ui.world.folders.create_folder(owner, "Comics").expect("comics");
        let dnd = app.ui.world.folders.create_folder(owner, "D&D Maps").expect("dnd");
        let _warmups = app.ui.world.folders.create_folder(owner, "Warmups").expect("warmups");
        app.ui.world.folders.assign_canvas(owner, cids[0], Some(&comics.id), &cids).expect("a0");
        app.ui.world.folders.assign_canvas(owner, cids[1], Some(&comics.id), &cids).expect("a1");
        app.ui.world.folders.assign_canvas(owner, cids[5], Some(&comics.id), &cids).expect("a5");
        app.ui.world.folders.assign_canvas(owner, cids[2], Some(&dnd.id), &cids).expect("a2");
        app.ui.world.folders.assign_canvas(owner, cids[3], Some(&dnd.id), &cids).expect("a3");
        app.ui.world.message = None;
        app.session.worlds.error = None;
    });

    let owner = harness.state().session.worlds.account.as_ref().expect("acct").profile;
    let cids: Vec<CanvasId> = harness.state().session.worlds.items.iter().map(|i| i.canvas).collect();
    let comics_id = harness.state().ui.world.folders.folders_for(owner).iter().find(|f| f.name == "Comics").expect("comics").id.clone();
    let dnd_id = harness.state().ui.world.folders.folders_for(owner).iter().find(|f| f.name == "D&D Maps").expect("dnd").id.clone();

    // Generate real 160x100 artwork thumbnails for all 6 canvases so 2x2 folder mosaics show genuine art.
    let device = harness.state().session.worlds.account.as_ref().expect("acct").device;
    let names: Vec<String> = harness.state().session.worlds.items.iter().map(|i| i.name.clone()).collect();
    for (idx, (cid, name)) in cids.iter().copied().zip(names.iter()).enumerate() {
        let (summary, world_arc) = make_art_world(cid, owner, device, name, idx);
        harness.state_mut().session.worlds.active = Some(Canvas {
            viewer: Viewer { camera: coordinates::home(summary.canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            info: summary,
            canonical: Arc::clone(&world_arc),
            display: world_arc,
            pending: 0,
            notice: None,
        });
        for _ in 0..35 {
            harness.run_steps(2);
            if harness.state_mut().session.world_thumbnail(cid).ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    // Restore first canvas as active.
    let (s0, w0) = make_art_world(cids[0], owner, device, &names[0], 0);
    harness.state_mut().session.worlds.active = Some(Canvas {
        viewer: Viewer { camera: coordinates::home(s0.canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
        info: s0,
        canonical: Arc::clone(&w0),
        display: w0,
        pending: 0,
        notice: None,
    });
    harness.state_mut().ui.world.message = None;
    harness.state_mut().session.worlds.error = None;
    harness.run_steps(4);

    after_init(&mut harness, owner, &cids, &comics_id, &dnd_id);
    harness.state_mut().ui.world.message = None;
    harness.state_mut().session.worlds.error = None;
    harness.run_steps(6);
    let img = harness.render().expect("wgpu offscreen render");
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn world_folders_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_WORLD_FOLDERS_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");
    let size = vec2(1280.0, 720.0);

    // 1. Dark theme: Browse view with 3 folder cards (2x2 real artwork mosaics + empty folder) & unfiled canvas.
    render_folder_screenshot(&out_dir, "01-dark-browse-folders.png", size, ThemeKind::ProMedium, |h, _, _, _, _| {
        h.state_mut().ui.world.canvas_gallery_open = true;
        h.state_mut().ui.world.folder_ui.view = FolderView::Browse;
    });

    // 2. Dark theme: Inside "Comics" folder view.
    render_folder_screenshot(&out_dir, "02-dark-inside-folder.png", size, ThemeKind::ProMedium, |h, _, _, comics_id, _| {
        h.state_mut().ui.world.canvas_gallery_open = true;
        h.state_mut().ui.world.folder_ui.view = FolderView::Folder(comics_id.to_owned());
    });

    // 3. Dark theme: Flat "All" view showing folder chips + card move-to-folder popup open.
    render_folder_screenshot(&out_dir, "03-dark-all-view-and-move-popup.png", size, ThemeKind::ProMedium, |h, _, cids, _, _| {
        h.state_mut().ui.world.canvas_gallery_open = true;
        h.state_mut().ui.world.folder_ui.view = FolderView::All;
        h.run_steps(4);
        click_control(h, size, &format!("world.card.folder.{}", cids[0].as_str()));
    });

    // 4. Dark theme: Inline "New folder" bar open.
    render_folder_screenshot(&out_dir, "04-dark-inline-create-folder.png", size, ThemeKind::ProMedium, |h, _, _, _, _| {
        h.state_mut().ui.world.canvas_gallery_open = true;
        h.state_mut().ui.world.folder_ui.view = FolderView::Browse;
        h.state_mut().ui.world.folder_ui.begin_create(None);
        h.state_mut().ui.world.folder_ui.create_input = "Character Studies".into();
    });

    // 5. Light theme: Browse view with 3 folder cards + unfiled canvas.
    render_folder_screenshot(&out_dir, "05-light-browse-folders.png", size, ThemeKind::ProLight, |h, _, _, _, _| {
        h.state_mut().ui.world.canvas_gallery_open = true;
        h.state_mut().ui.world.folder_ui.view = FolderView::Browse;
    });

    // 6. Light theme: Inside "D&D Maps" folder with calm inline delete confirmation open.
    render_folder_screenshot(&out_dir, "06-light-inside-folder-delete-confirm.png", size, ThemeKind::ProLight, |h, _, _, _, dnd_id| {
        h.state_mut().ui.world.canvas_gallery_open = true;
        h.state_mut().ui.world.folder_ui.view = FolderView::Folder(dnd_id.to_owned());
        h.state_mut().ui.world.folder_ui.begin_delete(dnd_id.to_owned(), "D&D Maps".into());
    });
}
