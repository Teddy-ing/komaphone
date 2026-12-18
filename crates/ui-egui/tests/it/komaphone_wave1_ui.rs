//! Wave 1 headless UI integration regression tests covering the dedicated toolbar-free
//! Home Hub, persistent Account Pill, inline Sign-In Gate, offline solo drawing flow,
//! `komaphone://` deep-link continuity, Advanced escape hatch, and `HIC-09` secret redaction.

use std::path::PathBuf;
use std::sync::Arc;

use egui::{Event, PointerButton, Pos2, Rect, Vec2, vec2};
use egui_kittest::kittest::Queryable;
use photocraft_engine::Session;
use photocraft_engine::gallery::GalleryItem;
use photocraft_engine::party::ProjectId;
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::scene::{
    CanvasId, OwnerId,
    shared::{DeviceId, OpId},
};
use photocraft_engine::worlds::{Account as WorldAccount, InvitePreview};
use photocraft_ui_egui::komaphone_account::PostSignInTarget;
use photocraft_ui_egui::{PhotocraftApp, Services, Tool, komaphone_workspace};
use serde_json::json;

type Wave1Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const WINDOWS_CAPTION_WIDTH: f32 = 138.0;

const DRAWING_CHROME_IDS: &[&str] = &[
    "tool.Brush",
    "tool.Eraser",
    "layers.menu",
    "workspace.zoom",
    "workspace.dimensions",
    "workspace.saveToGallery",
    "edit.undo",
    "edit.redo",
    "workspace.workroom",
    "workspace.room",
];

const HOME_VISIBLE_IDS: &[&str] = &[
    "home.gallery",
    "account.pill",
    "home.banner.signIn",
    "home.quickJoin.input",
    "home.quickJoin.submit",
    "home.room",
    "home.worlds",
    "home.new",
    "home.recent.openGallery",
    "file.placeEmbedded",
    "workspace.advanced",
];

fn offline_update_stub() -> photocraft_engine::updates_cmds::CheckFn {
    Box::new(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(Ok(None));
        Ok(rx)
    })
}

fn build_harness(
    size: Vec2,
    wgpu: bool,
    with_local_projects: bool,
    with_rooms: bool,
    with_updates: bool,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
) -> (Wave1Harness, Option<tempfile::TempDir>) {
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
        let mut services = Services::default();
        if with_updates {
            services.check_updates = Some(offline_update_stub());
        }
        let mut session = Session::new();
        if let Some(path) = rooms_path {
            session.enable_rooms(path, Default::default()).expect("enable rooms");
        }
        if let Some(path) = drafts_path {
            session.enable_local_projects(path, Default::default()).expect("enable local projects");
        }
        let mut app = PhotocraftApp::new(session, services);
        // Match real desktop Komaphone launch defaults (apps/photocraft/src/main.rs).
        app.ui.komaphone.enabled = true;
        app.ui.tool = Tool::Brush;
        app.custom_titlebar = true;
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

fn press(harness: &mut Wave1Harness, pos: Pos2, pressed: bool) {
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Default::default() });
    harness.step();
}

fn click_control(harness: &mut Wave1Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = komaphone_workspace::control_rect(&harness.ctx, id).unwrap_or_else(|| panic!("missing control `{id}` at {size:?}"));
    assert!(viewport_rect(size).contains_rect(rect), "control `{id}` clipped outside {size:?}: {rect:?}");
    let pos = rect.center();
    press(harness, pos, true);
    press(harness, pos, false);
    harness.run_steps(4);
}

fn set_signed_in_room_status(app: &mut PhotocraftApp, display_name: &str) {
    app.session.rooms.status = serde_json::from_value(json!({
        "hosted": true,
        "signed_in": true,
        "paired": true,
        "polling": true,
        "connected": true,
        "endpoint": "https://komaphone.tedsoftware.org",
        "profile": {
            "id": "11111111111111111111111111111111",
            "device": "22222222222222222222222222222222",
            "display_name": display_name
        }
    }))
    .expect("valid signed-in rooms status");
}

fn test_world_account() -> WorldAccount {
    WorldAccount {
        endpoint: "https://komaphone.tedsoftware.org".into(),
        profile: OwnerId::new("11111111111111111111111111111111").expect("owner id"),
        device: DeviceId::new("22222222222222222222222222222222").expect("device id"),
    }
}

fn sample_gallery_item(seed: u64, title: &str, kind: &str, draft: bool, updated_at: &str) -> GalleryItem {
    GalleryItem {
        id: ProjectId::new(&format!("{seed:032x}")).expect("project id"),
        title: title.into(),
        kind: kind.into(),
        authors: vec!["Maya".into()],
        updated_at: updated_at.into(),
        favorite: false,
        trashed: false,
        complete: true,
        draft,
        revision: 3,
        state: if draft { "Draft".into() } else { "Saved".into() },
        source_projects: vec![],
        saved_matches_head: false,
        has_saved_copy: !draft,
        has_unsaved_edits: draft,
        untouched_blank: false,
        covered_by_game: false,
    }
}

fn make_landscape_thumb(w: u32, h: u32) -> Arc<RoomImage> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let mountain1 = 0.56 - 0.16 * ((fx * 5.2).sin().abs()) - 0.06 * ((fx * 11.0 + 0.8).cos());
            let mountain2 = 0.68 - 0.11 * ((fx * 7.5 + 1.4).sin().abs());
            let sun_dx = fx - 0.72;
            let sun_dy = (fy - 0.28) * (h as f32 / w as f32);
            let sun_d = (sun_dx * sun_dx + sun_dy * sun_dy).sqrt();
            let (r, g, b) = if fy > 0.76 {
                // Reflective twilight lake
                let wave = ((fx * 28.0 + fy * 16.0).sin() * 8.0) as i32;
                ((42 + wave).clamp(0, 255) as u8, (64 + wave).clamp(0, 255) as u8, (96 + wave).clamp(0, 255) as u8)
            } else if fy > mountain2 {
                (38, 52, 62)
            } else if fy > mountain1 {
                (68, 78, 102)
            } else if sun_d < 0.085 {
                (248, 224, 168)
            } else {
                let r = (56.0 + fy * 170.0).min(242.0) as u8;
                let g = (76.0 + fy * 112.0).min(190.0) as u8;
                let b = (128.0 + fy * 38.0).min(176.0) as u8;
                (r, g, b)
            };
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn make_slime_thumb(w: u32, h: u32) -> Arc<RoomImage> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let (mut r, mut g, mut b) = (242u8, 239u8, 232u8);
            // Subtle notebook grid
            if x % 24 == 0 || y % 24 == 0 {
                r = 224;
                g = 222;
                b = 216;
            }
            // Ground shadow ellipse
            let sdx = (fx - 0.50) / 0.24;
            let sdy = (fy - 0.80) / 0.065;
            if sdx * sdx + sdy * sdy < 1.0 {
                r = 186;
                g = 184;
                b = 178;
            }
            // Bouncy teal slime body
            let bdx = (fx - 0.50) / 0.22;
            let bdy = (fy - 0.54) / 0.25;
            let dist = bdx * bdx + bdy * bdy;
            if dist < 1.0 && fy < 0.74 {
                if dist > 0.84 {
                    (r, g, b) = (32, 82, 74);
                } else {
                    (r, g, b) = (74, 178, 152);
                }
                // Highlight
                let hdx = (fx - 0.41) / 0.055;
                let hdy = (fy - 0.43) / 0.045;
                if hdx * hdx + hdy * hdy < 1.0 {
                    (r, g, b) = (196, 240, 228);
                }
                // Eyes
                for ex in [0.44_f32, 0.56_f32] {
                    let edx = (fx - ex) / 0.024;
                    let edy = (fy - 0.53) / 0.038;
                    if edx * edx + edy * edy < 1.0 {
                        (r, g, b) = (30, 36, 44);
                    }
                }
            }
            // Motion arc lines
            let adx = fx - 0.50;
            let ady = fy - 0.52;
            let ar = (adx * adx + ady * ady).sqrt();
            if fy < 0.36 && (ar - 0.30).abs() < 0.012 && (0.28..0.72).contains(&fx) {
                (r, g, b) = (64, 132, 224);
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn make_botanical_thumb(w: u32, h: u32) -> Arc<RoomImage> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let (mut r, mut g, mut b) = (246u8, 242u8, 232u8);
            // Watercolor wash behind leaf
            let wdx = (fx - 0.52) / 0.34;
            let wdy = (fy - 0.48) / 0.34;
            if wdx * wdx + wdy * wdy < 1.0 {
                (r, g, b) = (224, 236, 224);
            }
            // Curved diagonal stem
            let stem_x = 0.25 + (1.0 - fy) * 0.48 + (fy * 3.8).sin() * 0.03;
            if (fx - stem_x).abs() < 0.012 && (0.16..0.88).contains(&fy) {
                (r, g, b) = (56, 98, 66);
            }
            // Three leaves along stem
            for &(lx, ly, rx, ry) in &[(0.40_f32, 0.64_f32, 0.12_f32, 0.06_f32), (0.60, 0.48, 0.13, 0.065), (0.48, 0.30, 0.11, 0.06)] {
                let d = ((fx - lx) / rx).powi(2) + ((fy - ly) / ry).powi(2);
                if d < 1.0 {
                    (r, g, b) = if d > 0.80 { (46, 86, 56) } else { (92, 148, 98) };
                }
            }
            // Warm terracotta blossom at top right
            let fdx = (fx - 0.68) / 0.085;
            let fdy = (fy - 0.24) / 0.11;
            if fdx * fdx + fdy * fdy < 1.0 {
                (r, g, b) = (214, 114, 86);
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn make_corpse_thumb(w: u32, h: u32) -> Arc<RoomImage> {
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let fy = y as f32 / h as f32;
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let (mut r, mut g, mut b) = (238u8, 236u8, 232u8);
            // 3-panel Exquisite Corpse fold lines
            if (fy - 0.34).abs() < 0.008 || (fy - 0.67).abs() < 0.008 {
                (r, g, b) = (74, 138, 224);
            } else if fy < 0.34 {
                // Top panel: cat head silhouette
                let d = ((fx - 0.50) / 0.15).powi(2) + ((fy - 0.20) / 0.12).powi(2);
                if d < 1.0 {
                    (r, g, b) = (64, 68, 82);
                }
            } else if fy < 0.67 {
                // Middle panel: brass clockwork torso
                if (0.36..0.64).contains(&fx) && (0.39..0.63).contains(&fy) {
                    (r, g, b) = (188, 146, 82);
                }
                let gdx = (fx - 0.50) / 0.06;
                let gdy = (fy - 0.51) / 0.08;
                if gdx * gdx + gdy * gdy < 1.0 {
                    (r, g, b) = (68, 72, 82);
                }
            } else {
                // Bottom panel: striped boots
                if ((0.38..0.46).contains(&fx) || (0.54..0.62).contains(&fx)) && (0.70..0.92).contains(&fy) {
                    (r, g, b) = if (y / 6) % 2 == 0 { (182, 82, 76) } else { (56, 62, 74) };
                }
            }
            let idx = ((y * w + x) * 4) as usize;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    Arc::new(RoomImage { width: w, height: h, rgba })
}

fn populate_recent_artwork(app: &mut PhotocraftApp) {
    let items = vec![
        sample_gallery_item(1, "Mountain Sunrise", "project", false, "2026-12-15T18:30:00Z"),
        sample_gallery_item(2, "Bouncing Slime", "animation", false, "2026-12-15T16:10:00Z"),
        sample_gallery_item(3, "Botanical Study", "project", true, "2026-12-15T14:45:00Z"),
        sample_gallery_item(4, "Clockwork Cat", "creature", false, "2026-12-14T21:20:00Z"),
    ];
    let thumbs = [make_landscape_thumb(240, 150), make_slime_thumb(240, 150), make_botanical_thumb(240, 150), make_corpse_thumb(240, 150)];
    for (item, thumb) in items.iter().zip(thumbs) {
        app.session.gallery.thumbnails.insert((item.id, item.draft), thumb);
    }
    app.session.gallery.items = items;
    app.ui.komaphone.home_gallery_requested = true;
}

// ========================================================================= 1. Toolbar-Free Home Hub

#[test]
fn toolbar_free_home_hub_at_1280_and_1600() {
    for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
        let (harness, _tmp) = build_harness(size, false, true, false, true, |_| {});
        assert!(harness.state().session.documents().is_empty());
        assert!(harness.state().ui.komaphone.enabled);
        assert!(komaphone_workspace::is_home_active(harness.state()), "Home Hub must be active at {size:?}");

        // Zero drawing chrome on Home Hub.
        for forbidden in DRAWING_CHROME_IDS {
            assert!(komaphone_workspace::control_rect(&harness.ctx, forbidden).is_none(), "drawing chrome `{forbidden}` leaked onto Home Hub at {size:?}");
        }

        // Top bar has Gallery, NOT Updates; Updates sits in the bottom footer.
        let gallery = komaphone_workspace::control_rect(&harness.ctx, "home.gallery").expect("home.gallery");
        assert!(gallery.top() >= 0.0 && gallery.bottom() <= 48.0, "home.gallery must sit in top 48px bar: {gallery:?}");

        let updates = komaphone_workspace::control_rect(&harness.ctx, "home.updates").expect("home.updates when check_updates enabled");
        assert!(viewport_rect(size).contains_rect(updates), "home.updates clipped at {size:?}: {updates:?}");
        assert!(updates.top() > 48.0, "home.updates must NOT sit in top 48px bar: {updates:?}");
        if (size.y - 720.0).abs() < 1.0 {
            assert!(updates.top() > 640.0, "home.updates must sit in bottom footer (y > 640 at 1280x720): {updates:?}");
        } else {
            assert!(updates.top() > size.y - 80.0, "home.updates must sit in bottom footer at {size:?}: {updates:?}");
        }

        // All visible Home controls contained within viewport with zero clipping.
        let vp = viewport_rect(size);
        for id in HOME_VISIBLE_IDS {
            let rect = komaphone_workspace::control_rect(&harness.ctx, id).unwrap_or_else(|| panic!("missing `{id}` at {size:?}"));
            assert!(vp.contains_rect(rect), "Home control `{id}` clipped at {size:?}: {rect:?}");
        }

        // Account pill stays clear of Windows caption buttons and never overlaps Gallery.
        let pill = komaphone_workspace::control_rect(&harness.ctx, "account.pill").expect("account.pill");
        assert!(pill.right() <= size.x - WINDOWS_CAPTION_WIDTH, "account.pill overlaps Windows caption buttons at {size:?}: {pill:?}");
        assert!(!gallery.intersects(pill), "home.gallery overlaps account.pill: {gallery:?} vs {pill:?}");

        // Key sibling controls do not intersect.
        let qj_in = komaphone_workspace::control_rect(&harness.ctx, "home.quickJoin.input").unwrap();
        let qj_sub = komaphone_workspace::control_rect(&harness.ctx, "home.quickJoin.submit").unwrap();
        assert!(!qj_in.intersects(qj_sub), "quickJoin input/submit overlap: {qj_in:?} vs {qj_sub:?}");

        let party_start = komaphone_workspace::control_rect(&harness.ctx, "home.room").unwrap();
        assert_eq!(komaphone_workspace::control_rect(&harness.ctx, "home.party.start"), Some(party_start), "home.party.start must alias home.room");
        assert!(komaphone_workspace::control_rect(&harness.ctx, "home.party.create").is_none(), "home.party.create must be removed");
        assert!(komaphone_workspace::control_rect(&harness.ctx, "home.party.join").is_none(), "home.party.join must be removed");
        assert!(harness.query_by_label("Start").is_some(), "Party Game card must show single Start button when not in a room");
        assert!(harness.query_by_label("Create Room").is_none(), "Create Room must be removed");
        assert!(harness.query_by_label("Join Code").is_none(), "Join Code must be removed");

        assert!(komaphone_workspace::control_rect(&harness.ctx, "home.canvases").is_none(), "home.canvases must be removed");
        let import = komaphone_workspace::control_rect(&harness.ctx, "file.placeEmbedded").unwrap();
        let adv = komaphone_workspace::control_rect(&harness.ctx, "workspace.advanced").unwrap();
        assert!(!import.intersects(updates), "footer import/updates overlap");
        assert!(!updates.intersects(adv), "footer updates/advanced overlap");

        // Recent Artwork 4-card grid: unclipped and strictly separated (no horizontal overlap).
        let (recent_harness, _recent_tmp) = build_harness(size, false, true, false, false, |app| {
            set_signed_in_room_status(app, "Maya");
            populate_recent_artwork(app);
        });
        let recent_rects: Vec<Rect> = (0..4)
            .map(|i| {
                let r = komaphone_workspace::control_rect(&recent_harness.ctx, &format!("home.recent.{i}"))
                    .unwrap_or_else(|| panic!("missing home.recent.{i} at {size:?}"));
                assert!(vp.contains_rect(r), "home.recent.{i} clipped at {size:?}: {r:?}");
                r
            })
            .collect();
        for i in 0..3 {
            assert!(
                recent_rects[i].right() + 8.0 <= recent_rects[i + 1].left(),
                "Recent Artwork cards {i} and {} overlap at {size:?}: {:?} vs {:?}",
                i + 1,
                recent_rects[i],
                recent_rects[i + 1]
            );
        }
    }
}

// ========================================================================= 2. Offline Solo Drawing & ← Home

#[test]
fn offline_solo_drawing_and_home_back_preserve_document() {
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, true, false, false, |_| {});
    assert!(komaphone_workspace::is_home_active(harness.state()));
    assert!(harness.state().session.documents().is_empty());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.resume").is_none());

    // 1. Clicking home.new while signed out immediately creates a local solo drawing.
    click_control(&mut harness, size, "home.new");
    assert_eq!(harness.state().session.documents().len(), 1, "home.new must create a local drawing while signed out");
    let doc_id = harness.state().session.active().expect("active doc").doc.id;
    assert!(!komaphone_workspace::is_home_active(harness.state()));
    assert!(!harness.state().ui.komaphone.home_open);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "tool.Brush").is_some(), "drawing tools visible");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "tool.Eraser").is_some());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "workspace.home").is_some());
    for home_only in ["home.new", "home.room", "home.worlds", "home.gallery", "home.banner.signIn", "home.quickJoin.input"] {
        assert!(komaphone_workspace::control_rect(&harness.ctx, home_only).is_none(), "Home-only control `{home_only}` must be forgotten when drawing");
    }

    // 2. Clicking workspace.home returns to Home Hub WITHOUT closing the solo drawing.
    click_control(&mut harness, size, "workspace.home");
    assert_eq!(harness.state().session.documents().len(), 1, "workspace.home must not close open drawing");
    assert_eq!(harness.state().session.active().expect("active doc").doc.id, doc_id);
    assert!(komaphone_workspace::is_home_active(harness.state()));
    assert!(harness.state().ui.komaphone.home_open);
    for drawing_only in DRAWING_CHROME_IDS {
        assert!(
            komaphone_workspace::control_rect(&harness.ctx, drawing_only).is_none(),
            "drawing control `{drawing_only}` must be forgotten after returning Home"
        );
    }
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.resume").is_some(), "home.resume must appear when a drawing is open");

    // 3. Clicking home.resume returns straight back to the open solo drawing.
    click_control(&mut harness, size, "home.resume");
    assert!(!komaphone_workspace::is_home_active(harness.state()));
    assert!(!harness.state().ui.komaphone.home_open);
    assert_eq!(harness.state().session.documents().len(), 1);
    assert_eq!(harness.state().session.active().expect("active doc").doc.id, doc_id);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "tool.Brush").is_some());
}

// ========================================================================= 3. Account Pill Transitions

#[test]
fn account_pill_signed_out_and_signed_in_transitions() {
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, false, false, false, |_| {});

    // Signed-out: banner visible, clicking account.pill opens popover with 14 themes + Sign in CTA.
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.banner.signIn").is_some());
    assert!(!harness.state().ui.account.modal_open);
    click_control(&mut harness, size, "account.pill");
    assert!(harness.state().ui.account.popover_open, "signed-out account.pill opens theme/account popover");
    assert!(!harness.state().ui.account.modal_open);
    for kind in photocraft_ui_egui::theme::ThemeKind::ALL {
        let id = format!("account.theme.{}", kind.id());
        let r = komaphone_workspace::control_rect(&harness.ctx, &id).unwrap_or_else(|| panic!("missing theme swatch `{id}`"));
        assert!(viewport_rect(size).contains_rect(r), "theme swatch `{id}` clipped: {r:?}");
    }
    click_control(&mut harness, size, "account.popover.signIn");
    assert!(harness.state().ui.account.modal_open, "clicking Sign in with Google inside popover opens inline Sign-In modal");

    // Dismiss modal, then sign in/pair with display name "Maya".
    click_control(&mut harness, size, "account.modal.close");
    assert!(!harness.state().ui.account.modal_open);

    set_signed_in_room_status(harness.state_mut(), "Maya");
    harness.run_steps(4);

    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.banner.signIn").is_none(), "signed-out banner rect must be forgotten once signed in");
    assert!(harness.query_by_label("Maya").is_some(), "signed-in account pill must expose the user's display name");

    // Clicking signed-in account.pill opens status popover containing komaphone.account.signOut.
    click_control(&mut harness, size, "account.pill");
    assert!(harness.state().ui.account.popover_open, "clicking signed-in account.pill opens status popover");
    let sign_out = komaphone_workspace::control_rect(&harness.ctx, "komaphone.account.signOut").expect("popover must contain komaphone.account.signOut");
    assert!(viewport_rect(size).contains_rect(sign_out), "sign-out button clipped: {sign_out:?}");
}

// ========================================================================= 4. Signed-Out Open Canvases Gate + Local Fallback + Auto-Resume

#[test]
fn signed_out_open_canvases_gate_local_fallback_and_auto_resume() {
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, true, false, false, |_| {});

    // 1. Clicking home.worlds while signed out opens inline Sign-In modal (SharedCanvases) without Local Infinite Canvases fallback.
    click_control(&mut harness, size, "home.worlds");
    assert!(harness.state().ui.account.modal_open);
    assert_eq!(harness.state().ui.account.post_sign_in, Some(PostSignInTarget::SharedCanvases));
    assert!(!harness.state().ui.world.open);
    assert!(harness.query_by_label("Open Local Infinite Canvases (offline)").is_none());
    assert!(komaphone_workspace::control_rect(&harness.ctx, "account.modal.localCanvases").is_none());

    // 2. Completing sign-in auto-resumes Shared Canvases.
    set_signed_in_room_status(harness.state_mut(), "Maya");
    harness.state_mut().session.worlds.account = Some(test_world_account());
    harness.run_steps(4);

    assert!(!harness.state().ui.account.modal_open, "sign-in auto-closes modal");
    assert!(harness.state().ui.account.post_sign_in.is_none());
    assert!(harness.state().ui.world.open, "sign-in auto-opens Shared Canvases");
    assert!(!harness.state().ui.komaphone.home_open);
}

// ========================================================================= 5. Signed-Out Deep-Link -> Sign-In -> invite_preview_modal Continuity

#[test]
fn signed_out_deep_link_preserves_invite_through_sign_in_to_preview_modal() {
    let size = vec2(1280.0, 720.0);
    let secret = "SECRET-INVITE-9988";
    let uri = format!("komaphone://join/{secret}?endpoint=https://komaphone.tedsoftware.org");
    let (mut harness, _tmp) = build_harness(size, false, true, false, false, |_| {});

    // 1. Open komaphone:// deep-link while signed out.
    harness.state_mut().open_komaphone_uri(&uri).expect("parse and queue deep link");
    harness.run_steps(4);

    assert!(!harness.state().ui.world.open, "signed-out deep-link must NOT strand on disconnected Shared Canvases");
    assert!(harness.state().ui.account.modal_open, "signed-out deep-link must open inline Sign-In modal");
    assert_eq!(harness.state().ui.account.post_sign_in, Some(PostSignInTarget::DeepLinkInvite));
    assert!(harness.state().ui.world.message.is_none(), "signed-out deep-link must not set error banner");

    // HIC-09: raw invite secret must never leak into Debug, serde JSON, or world.message.
    let ui_debug = format!("{:?}", harness.state().ui);
    let ui_json = serde_json::to_string(&harness.state().ui).expect("serialize UiState");
    assert!(!ui_debug.contains(secret), "HIC-09: raw invite secret leaked in UiState Debug: {ui_debug}");
    assert!(!ui_json.contains(secret), "HIC-09: raw invite secret leaked in UiState serde JSON");
    assert!(!harness.state().ui.world.message.as_deref().unwrap_or("").contains(secret), "HIC-09: raw invite secret leaked in world.message");

    // Clear accept_code before sign-in so restoration proves pending_deep_link survived prune (None -> Some)
    // and was consumed by komaphone_world::show -> sync_pending_state -> komaphone.world.previewInvite.
    harness.state_mut().ui.world.accept_code.clear();

    // 2. Complete sign-in (None -> Some(account)) through real logic_frame (prune) + ui_frame (sync_post_sign_in + world::show).
    set_signed_in_room_status(harness.state_mut(), "Maya");
    harness.state_mut().session.worlds.account = Some(test_world_account());
    harness.run_steps(5);

    assert!(!harness.state().ui.account.modal_open, "sign-in auto-closes inline gate");
    assert!(harness.state().ui.world.open, "sign-in transitions into Shared Canvases");
    assert!(!harness.state().ui.komaphone.home_open);
    assert_eq!(harness.state().ui.world.accept_code, secret, "pending_deep_link must survive None->Some prune and feed komaphone.world.previewInvite");
    assert!(harness.state().ui.world.message.is_some(), "sync_pending_state must fire komaphone.world.previewInvite on transition");
    assert!(!harness.state().ui.world.message.as_deref().unwrap_or("").contains(secret), "HIC-09: previewInvite feedback must never leak raw invite secret");

    // 3. Populate session.worlds.invite_preview -> renders invite_preview_modal with clickable Join & Cancel.
    let preview = InvitePreview {
        canvas: CanvasId::new("33333333333333333333333333333333").expect("canvas id"),
        invite: OpId::new("44444444444444444444444444444444").expect("op id"),
        name: "Studio Mural".into(),
        owner_label: "Alex".into(),
        member_count: 5,
        expires_at_ms: 1_900_000_000_000,
        code_or_token: secret.into(),
        endpoint: Some("https://komaphone.tedsoftware.org".into()),
    };
    harness.state_mut().session.worlds.invite_preview = Some(preview.clone());
    harness.run_steps(4);

    let join_rect = komaphone_workspace::control_rect(&harness.ctx, "world.invitePreview.join").expect("world.invitePreview.join");
    let cancel_rect = komaphone_workspace::control_rect(&harness.ctx, "world.invitePreview.cancel").expect("world.invitePreview.cancel");
    assert!(viewport_rect(size).contains_rect(join_rect), "invitePreview.join clipped: {join_rect:?}");
    assert!(viewport_rect(size).contains_rect(cancel_rect), "invitePreview.cancel clipped: {cancel_rect:?}");
    assert!(harness.query_by_label("Studio Mural").is_some());

    // Clicking Join executes komaphone.world.accept without leaking the secret.
    click_control(&mut harness, size, "world.invitePreview.join");
    assert!(!harness.state().ui.world.message.as_deref().unwrap_or("").contains(secret), "HIC-09: join action must never leak secret");

    // Clicking Cancel invokes komaphone.world.previewInvite.cancel and clears invite_preview.
    harness.state_mut().session.worlds.invite_preview = Some(preview);
    harness.run_steps(3);
    click_control(&mut harness, size, "world.invitePreview.cancel");
    assert!(harness.state().session.worlds.invite_preview.is_none(), "Cancel must clear invite_preview");
}

// ========================================================================= 6. Advanced Escape Hatch & HIC-09 Redaction

#[test]
fn advanced_escape_hatch_roundtrip_and_hic09_secret_redaction() {
    let size = vec2(1280.0, 720.0);
    let (mut harness, _tmp) = build_harness(size, false, true, false, false, |_| {});

    assert!(harness.state().ui.komaphone.enabled);
    assert!(komaphone_workspace::is_home_active(harness.state()));

    // Clicking workspace.advanced switches to full PhotoCraft Advanced.
    click_control(&mut harness, size, "workspace.advanced");
    assert!(!harness.state().ui.komaphone.enabled, "workspace.advanced must exit Komaphone mode");
    assert!(komaphone_workspace::control_rect(&harness.ctx, "workspace.drawing").is_some(), "Advanced mode must show return bar");

    // Clicking workspace.drawing returns cleanly to Komaphone Home Hub.
    click_control(&mut harness, size, "workspace.drawing");
    assert!(harness.state().ui.komaphone.enabled, "workspace.drawing must return to Komaphone mode");
    assert!(komaphone_workspace::is_home_active(harness.state()));
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.new").is_some());

    // HIC-09: populate all secret-bearing UI inputs/fields with distinct canaries.
    let c_quick_join = "CANARY-QUICKJOIN-1111";
    let c_admission = "CANARY-ADMISSION-2222";
    let c_invitation = "CANARY-INVITATION-3333";
    let c_deep_link = "CANARY-DEEPLINK-4444";

    let app = harness.state_mut();
    app.ui.komaphone.quick_join.set(format!("komaphone://join/{c_quick_join}"));
    app.ui.rooms.admission = c_admission.into();
    app.ui.rooms.join_link = format!("komaphone://room/{}?invite={c_invitation}", "a".repeat(32));
    app.open_komaphone_uri(&format!("komaphone://join/{c_deep_link}?endpoint=https://komaphone.tedsoftware.org")).expect("queue canary deep link");

    let dbg = format!("{:?}", app.ui);
    let json_text = serde_json::to_string(&app.ui).expect("serialize UiState");
    for (name, canary) in
        [("quick_join", c_quick_join), ("rooms.admission", c_admission), ("rooms.join_link", c_invitation), ("pending_deep_link", c_deep_link)]
    {
        assert!(!dbg.contains(canary), "HIC-09: `{name}` canary leaked into UiState Debug");
        assert!(!json_text.contains(canary), "HIC-09: `{name}` canary leaked into UiState serde JSON");
    }
}

// ========================================================================= Visual QA Offscreen Screenshot Capture

fn render_wave1_screenshot(out_dir: &std::path::Path, filename: &str, size: Vec2, with_rooms: bool, configure: impl FnOnce(&mut PhotocraftApp) + 'static) {
    let (mut harness, _tmp) = build_harness(size, true, true, with_rooms, true, configure);
    // Let animations / layout settle cleanly.
    harness.run_steps(10);
    let img = harness.render().expect("wgpu offscreen render");
    assert_eq!(img.width(), size.x as u32);
    assert_eq!(img.height(), size.y as u32);
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn wave1_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_WAVE1_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

    for (tag, size) in [("1280x720", vec2(1280.0, 720.0)), ("1600x900", vec2(1600.0, 900.0))] {
        // 1 & 2: Home Hub signed-out.
        render_wave1_screenshot(&out_dir, &format!("home-signed-out-{tag}.png"), size, true, |app| {
            app.ui.komaphone.home_gallery_requested = true;
        });

        // 3 & 4: Home Hub signed-in with 4 realistic Recent Artwork items & crisp preview thumbnails.
        render_wave1_screenshot(&out_dir, &format!("home-signed-in-{tag}.png"), size, false, |app| {
            set_signed_in_room_status(app, "Maya");
            app.session.worlds.account = Some(test_world_account());
            populate_recent_artwork(app);
        });

        // 5 & 6: Signed-out komaphone:// deep-link inline Sign-In modal over Home Hub.
        render_wave1_screenshot(&out_dir, &format!("deeplink-signin-gate-{tag}.png"), size, true, |app| {
            app.ui.komaphone.home_gallery_requested = true;
            app.open_komaphone_uri("komaphone://join/ABCD-EFGH?endpoint=https://komaphone.tedsoftware.org").expect("open deep link");
        });
    }

    // 7 & 8: Home Hub while in a party room (Lobby and Archived) — quick-join hidden, Open Party + roster + Leave room.
    for (filename, phase, members) in [
        (
            "home-in-room-lobby-1280x720.png",
            "lobby",
            json!([
                {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": true},
                {"participant": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Alex"}, "connected": true, "ready": true},
                {"participant": {"id": "55555555555555555555555555555555", "device": "66666666666666666666666666666666", "display_name": "Sam"}, "connected": true, "ready": false}
            ]),
        ),
        (
            "home-in-room-archived-1280x720.png",
            "archived",
            json!([
                {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": true},
                {"participant": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Alex"}, "connected": true, "ready": true}
            ]),
        ),
    ] {
        render_wave1_screenshot(&out_dir, filename, vec2(1280.0, 720.0), true, move |app| {
            app.session.execute("komaphone.room.disconnect", json!({})).expect("pause room worker");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while app.session.rooms.busy() || app.session.rooms.status.paired {
                app.session.poll_rooms();
                assert!(std::time::Instant::now() < deadline, "timed out waiting for room worker disconnect");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            app.session.poll_rooms();
            set_signed_in_room_status(app, "Maya");
            app.session.worlds.account = Some(test_world_account());
            app.ui.rooms.view_reveal = false;
            app.session.rooms.status.room = Some(
                serde_json::from_value(json!({
                    "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "revision": 4,
                    "epoch": 1,
                    "phase": phase,
                    "round": 0,
                    "mode": {"kind": "animation", "rotations": 2},
                    "timer_ms": null,
                    "moderator": "11111111111111111111111111111111",
                    "members": members,
                    "waiting": [],
                    "paused": null,
                    "deadline_ms": null,
                    "assignment": null,
                    "reveal": []
                }))
                .expect("valid room"),
            );
            populate_recent_artwork(app);
        });
    }
}
