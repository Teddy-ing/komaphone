//! Wave 5 headless UI integration regression tests covering:
//! - Semantic `success*` token contrast invariants across all 14 `ThemeKind::ALL` themes and
//!   disabled primary/danger button recessed styling (`field` / `field_border` / `text_dim`,
//!   never `primary_bg` or `danger`).
//! - Cross-theme rendering, layout (zero clipping/overlap, caption-button clearance), contrast,
//!   and `egui_kittest` AccessKit checks across 8 representative dark & light themes on Home Hub,
//!   Party Lobby, Party Drawing Banner, Shared Canvas Option B (with `Layers` dock, `Review`
//!   transport pill, and `WorldTool::Line`), and Gallery (`160x160` grid + 3-row inspector).
//! - `1x–2x` HiDPI layout stability (`pixels_per_point = 1.0`, `1.5`, `2.0` at `1280x720` pt,
//!   `<= 2.0 pt` logical drift), Quick Wheel 4-corner clamping strictly inside
//!   `content_rect().shrink(4.0)`, and physical wgpu output dimensions (`1280x720`, `1920x1080`,
//!   `2560x1440`).
//! - Opt-in offscreen wgpu PNG screenshot capture gated behind `KOMAPHONE_WAVE5_SCREENSHOT_DIR`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::accesskit::Role;
use egui::{Color32, Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape, Vec2, vec2};
use egui_kittest::kittest::Queryable;
use photocraft_engine::Session;
use photocraft_engine::gallery::GalleryItem;
use photocraft_engine::gallery_media::{ReplayInfo, ReplayMoment};
use photocraft_engine::paint::{BrushSettings, presets};
use photocraft_engine::party::gallery::{GALLERY_SCHEMA, GalleryContent, GalleryManifest};
use photocraft_engine::party::room::{Assignment, AssignmentView, MemberView, Phase, Reference, RevealedEntry, RoomView};
use photocraft_engine::party::{
    AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, DeviceId, GameId, Mode, Participant, ParticipantId, ProjectId, ReplayId, ReplayRef, RoomId,
};
use photocraft_engine::rooms::corpse::{BAND_HEIGHT, SEAM_HEIGHT, WIDTH as CORPSE_WIDTH};
use photocraft_engine::rooms::media::RoomImage;
use photocraft_engine::scene::{
    Bookmark, CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, coordinates,
    shared::{AcceptedOp, DeviceId as WorldDeviceId, Edit, OpId, ReviewState, WorldOp, WorldState, review::Interval},
    world_protocol::{CanvasSummary, Member, Peer, Person},
};
use photocraft_engine::world_brush::to_stroke_brush;
use photocraft_engine::worlds::{Account, Canvas, Viewer};
use photocraft_ui_egui::control;
use photocraft_ui_egui::komaphone_account::semantic_emerald;
use photocraft_ui_egui::komaphone_gallery::{CompletedFilter, GallerySection};
use photocraft_ui_egui::komaphone_quick_wheel::{self, QuickWheelTarget};
use photocraft_ui_egui::komaphone_workspace;
use photocraft_ui_egui::komaphone_world::{WorldDockTab, WorldTool};
use photocraft_ui_egui::state::ColorPanelMode;
use photocraft_ui_egui::theme::{ThemeKind, Tokens};
use photocraft_ui_egui::{PhotocraftApp, Services, Tool};
use serde_json::json;

type Wave5Harness = egui_kittest::Harness<'static, PhotocraftApp>;

const DEFAULT_ENDPOINT: &str = "https://komaphone.tedsoftware.org";
const LOGICAL_SIZE: Vec2 = vec2(1280.0, 720.0);
const WINDOWS_CAPTION_WIDTH: f32 = 138.0;
const PARTY_BANNER_HEIGHT: f32 = 44.0;
const SOLO_HEADER_HEIGHT: f32 = 42.0;
const FOOTER_HEIGHT: f32 = 46.0;
const STUDIO_RAIL_WIDTH: f32 = 50.0;
const STUDIO_OPTIONS_HEIGHT: f32 = 38.0;
const WORLD_HEADER_HEIGHT: f32 = 44.0;
const WORLD_LEFT_RAIL_WIDTH: f32 = 44.0;
const WORLD_RIGHT_DOCK_WIDTH: f32 = 270.0;
const MAX_HIDPI_DRIFT_PT: f32 = 2.0;

const REPRESENTATIVE_THEMES: [ThemeKind; 8] = [
    ThemeKind::ProMedium,
    ThemeKind::Pro,
    ThemeKind::BreezeDark,
    ThemeKind::ProLight,
    ThemeKind::StudioLight,
    ThemeKind::SolarizedDark,
    ThemeKind::Classic,
    ThemeKind::ProLightGray,
];

const HOME_SIGNED_IN_IDS: &[&str] = &[
    "home.gallery",
    "account.pill",
    "home.quickJoin.input",
    "home.quickJoin.submit",
    "home.room",
    "home.worlds",
    "home.new",
    "home.recent.openGallery",
    "home.recent.0",
    "home.recent.1",
    "home.recent.2",
    "home.recent.3",
    "file.placeEmbedded",
    "workspace.advanced",
];

const SOLO_HEADER_IDS: &[&str] = &[
    "workspace.home",
    "workspace.workroom",
    "workspace.room",
    "workspace.gallery",
    "workspace.worlds",
    "komaphone.project.new",
    "workspace.saveToGallery",
    "file.placeEmbedded",
    "edit.undo",
    "edit.redo",
    "workspace.advanced",
    "account.pill",
];

const STUDIO_ACTION_IDS: &[&str] = &["edit.freeTransform", "select.deselect", "view.fitOnScreen", "view.actualPixels"];
const STUDIO_OPTIONS_IDS: &[&str] =
    &["brush.presets", "studio.brush.size", "studio.brush.opacity", "studio.brush.hardness", "studio.brush.smoothing", "brush.settings"];

const PARTY_BANNER_IDS: &[&str] =
    &["party.backToRoom", "corpse.preset.256", "corpse.preset.512", "corpse.preset.1024", "party.refDrawer.toggle", "komaphone.room.submit", "account.pill"];

const WORLD_HEADER_IDS: &[&str] = &["world.home", "world.canvasMenu", "world.syncPill", "world.revision", "world.share", "account.pill"];

const WORLD_TOOLS_STUDIO: &[&str] = &[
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
const WORLD_STUDIO_LINE_IDS: &[&str] = &["world.width", "world.opacity", "world.line.style", "world.line.arrows", "world.brush.lockWidth"];
const WORLD_DOCK_TABS: &[&str] = &["world.dock.tab.draw", "world.dock.tab.world", "world.sidebar.toggle"];

// ========================================================================= Color / Contrast Helpers

fn composite_over(fg: Color32, bg: Color32) -> Color32 {
    let [r, g, b, a] = fg.to_srgba_unmultiplied();
    if a == 255 {
        return Color32::from_rgb(r, g, b);
    }
    let t = f32::from(a) / 255.0;
    let blend = |x: u8, y: u8| -> u8 { (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round().clamp(0.0, 255.0) as u8 };
    Color32::from_rgb(blend(bg.r(), r), blend(bg.g(), g), blend(bg.b(), b))
}

fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let lin = |v: u8| {
        let c = f32::from(v) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    let lum = |c: Color32| 0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b());
    let (hi, lo) = if lum(a) > lum(b) { (lum(a), lum(b)) } else { (lum(b), lum(a)) };
    (hi + 0.05) / (lo + 0.05)
}

fn effective_text_color(text: &egui::epaint::TextShape) -> Color32 {
    if let Some(color) = text.override_text_color {
        return color;
    }
    for row in &text.galley.rows {
        for section in &row.visuals.mesh.vertices {
            if section.color != Color32::TRANSPARENT {
                return section.color;
            }
        }
    }
    text.galley.job.sections.first().map_or(text.fallback_color, |s| if s.format.color == Color32::PLACEHOLDER { text.fallback_color } else { s.format.color })
}

fn collect_text_samples(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect, Color32)> {
    fn visit(shape: &Shape, clip: Rect, out: &mut Vec<(String, Rect, Color32)>) {
        match shape {
            Shape::Text(text) => {
                let r = text.visual_bounding_rect().intersect(clip);
                if r.is_positive() {
                    out.push((text.galley.text().to_owned(), r, effective_text_color(text)));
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

fn collect_rect_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Rect, Color32, Color32)> {
    fn visit(shape: &Shape, clip: Rect, out: &mut Vec<(Rect, Color32, Color32)>) {
        match shape {
            Shape::Rect(rs) => {
                let r = rs.rect.intersect(clip);
                if r.is_positive() {
                    out.push((r, rs.fill, rs.stroke.color));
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

/// Estimates the composited opaque background behind `probe` by painting all non-transparent
/// clipped `Shape::Rect` entries that cover `probe` in painter order.
fn sample_bg_under(shapes: &[egui::epaint::ClippedShape], probe: Pos2, base: Color32) -> Color32 {
    let mut bg = base;
    for (r, fill, _) in collect_rect_shapes(shapes) {
        if r.contains(probe) && fill != Color32::TRANSPARENT {
            bg = composite_over(fill, bg);
        }
    }
    bg
}

// ========================================================================= Harness & Input Helpers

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

fn current_unix_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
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

struct HarnessCfg {
    size: Vec2,
    ppp: f32,
    theme: ThemeKind,
    wgpu: bool,
    with_local_projects: bool,
    with_rooms: bool,
}

impl Default for HarnessCfg {
    fn default() -> Self {
        Self { size: LOGICAL_SIZE, ppp: 1.0, theme: ThemeKind::ProMedium, wgpu: false, with_local_projects: false, with_rooms: false }
    }
}

fn build_harness(cfg: HarnessCfg, configure: impl FnOnce(&mut PhotocraftApp) + 'static) -> (Wave5Harness, Option<tempfile::TempDir>) {
    let temp = if cfg.with_local_projects || cfg.with_rooms { Some(tempfile::tempdir().expect("create tempdir")) } else { None };
    let drafts_path = cfg.with_local_projects.then(|| temp.as_ref().expect("tempdir").path().join("drafts.sqlite3"));
    let rooms_path = cfg.with_rooms.then(|| temp.as_ref().expect("tempdir").path().join("rooms.sqlite3"));
    let mut builder = egui_kittest::Harness::builder().with_size(cfg.size).with_pixels_per_point(cfg.ppp).with_step_dt(1.0 / 60.0).with_max_steps(64);
    if cfg.wgpu {
        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        builder = builder.with_render_options(render_options).wgpu();
    }
    let theme = cfg.theme;
    let wgpu = cfg.wgpu;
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
    assert_eq!(Tokens::get(&harness.ctx).kind, theme, "build_harness: theme reverted from {theme:?}");
    (harness, temp)
}

fn pointer_btn(harness: &mut Wave5Harness, pos: Pos2, button: PointerButton, pressed: bool, modifiers: Modifiers) {
    harness.event(Event::ModifiersChanged(modifiers));
    harness.event(Event::PointerMoved(pos));
    harness.event(Event::PointerButton { pos, button, pressed, modifiers });
    harness.step();
}

fn click_pos(harness: &mut Wave5Harness, pos: Pos2) {
    pointer_btn(harness, pos, PointerButton::Primary, true, Modifiers::NONE);
    pointer_btn(harness, pos, PointerButton::Primary, false, Modifiers::NONE);
}

fn click_control(harness: &mut Wave5Harness, size: Vec2, id: &str) {
    harness.run_steps(2);
    let rect = require_rect(&harness.ctx, size, id);
    click_pos(harness, rect.center());
    harness.run_steps(4);
}

fn viewport_rect(size: Vec2) -> Rect {
    Rect::from_min_size(Pos2::ZERO, size)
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
        assert!(a.right() + min_gap <= b.left() + 0.25, "horizontal order/overlap error at {size:?}: `{a_id}` ({a:?}) vs `{b_id}` ({b:?})");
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
            assert!(
                inter.width() <= 0.25 || inter.height() <= 0.25,
                "controls overlap at {size:?}: `{a_id}` ({a:?}) vs `{b_id}` ({b:?}) intersection={inter:?}"
            );
        }
    }
}

fn snapshot_rects(ctx: &egui::Context, size: Vec2, ids: &[&str]) -> BTreeMap<String, Rect> {
    ids.iter().map(|&id| (id.to_owned(), require_rect(ctx, size, id))).collect()
}

fn assert_rect_drift(label: &str, ppp: f32, baseline: &BTreeMap<String, Rect>, current: &BTreeMap<String, Rect>) {
    assert_eq!(baseline.len(), current.len(), "{label} ({ppp}x): rect key count mismatch");
    for (id, base) in baseline {
        let cur = current.get(id).unwrap_or_else(|| panic!("{label} ({ppp}x): missing `{id}`"));
        let dx0 = (cur.min.x - base.min.x).abs();
        let dy0 = (cur.min.y - base.min.y).abs();
        let dx1 = (cur.max.x - base.max.x).abs();
        let dy1 = (cur.max.y - base.max.y).abs();
        let max_d = dx0.max(dy0).max(dx1).max(dy1);
        assert!(max_d <= MAX_HIDPI_DRIFT_PT, "{label} ({ppp}x): `{id}` drifted {max_d:.2} pt > {MAX_HIDPI_DRIFT_PT}: base={base:?}, cur={cur:?}");
    }
}

// ========================================================================= Procedural Artwork & Fixtures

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
        has_saved_copy: !draft,
        has_unsaved_edits: false,
        untouched_blank: false,
        covered_by_game: false,
    }
}

fn make_project_manifest(project_seed: u64, title: &str) -> GalleryManifest {
    let pid = ProjectId::new(&hex32(u128::from(project_seed))).expect("pid");
    let asset = AssetRef { hash: AssetHash::new(&hex64(u128::from(project_seed))).expect("hash"), bytes: 256 };
    GalleryManifest {
        schema_version: GALLERY_SCHEMA,
        id: pid,
        title: title.into(),
        created_at: "2026-12-12T10:00:00Z".into(),
        updated_at: "2026-12-15T14:30:00Z".into(),
        authors: vec![make_participant(0, "Maya")],
        content: GalleryContent::Project { checkpoint: asset, direct_assets: vec![], replay: None },
        provenance: None,
        notes: vec![],
        fps: 6,
        looping: true,
    }
}

fn make_game_manifest(project_seed: u64, title: &str, mode: Mode) -> GalleryManifest {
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
    manifest
}

fn setup_signed_in_home(app: &mut PhotocraftApp) {
    set_signed_in_profile(app, make_participant(0, "Maya"), true);
    app.session.worlds.account = Some(Account {
        endpoint: DEFAULT_ENDPOINT.into(),
        profile: OwnerId::new(&hex32(0x1000)).expect("owner"),
        device: WorldDeviceId::new(&hex32(0x2000)).expect("device"),
    });
    let items = vec![
        make_gallery_item(1, "Mountain Sunrise", "project", false, false),
        make_gallery_item(2, "Bouncing Slime", "animation", false, false),
        make_gallery_item(3, "Botanical Study", "project", true, false),
        make_gallery_item(4, "Clockwork Cat", "creature", false, false),
    ];
    for (i, item) in items.iter().enumerate() {
        app.session.gallery.thumbnails.insert((item.id, item.draft), make_procedural_image(240, 150, i as u32));
    }
    app.session.gallery.items = items;
    app.ui.komaphone.home_open = true;
    app.ui.komaphone.home_gallery_requested = true;
}

fn setup_solo_studio(app: &mut PhotocraftApp) {
    app.run("file.new", json!({ "width": 960, "height": 720, "background": "white" })).expect("file.new");
    app.run("layer.new.layer", json!({ "name": "Ink Lines" })).expect("ink layer");
    let ink_id = app.session.active().expect("active").active_layer.expect("ink layer");
    app.run("layer.new.layer", json!({ "name": "Multiply Glow" })).expect("fx layer");
    let fx_id = app.session.active().expect("active").active_layer.expect("fx layer");
    app.run("layer.setProps", json!({ "layer": fx_id.0, "blend": "Multiply", "opacity": 0.72 })).expect("set multiply");
    app.run("layer.layerMask.revealAll", json!({})).expect("mask");
    app.run("layer.layerStyle.colorOverlay", json!({ "color": "#4f86f7" })).expect("effect");
    app.run("layer.select", json!({ "layer": ink_id.0 })).expect("select ink");
    for stroke in [
        json!({"points": [[180, 480], [320, 320], [480, 260], [660, 340], [780, 490]], "size": 46, "color": [0.24, 0.48, 0.72, 0.85], "seed": 21}),
        json!({"points": [[210, 520], [420, 430], [640, 450], [790, 540]], "size": 38, "color": [0.20, 0.58, 0.44, 0.90], "seed": 22}),
        json!({"points": [[640, 175], [642, 177]], "size": 74, "color": [0.95, 0.76, 0.34, 0.95], "seed": 23}),
        json!({"points": [[260, 490], [360, 355], [480, 295], [610, 365], [710, 490]], "size": 7, "color": [0.16, 0.19, 0.25, 1.0], "seed": 24}),
    ] {
        let _ = app.session.execute("paint.stroke", stroke);
    }
    set_signed_in_profile(app, make_participant(0, "Maya"), true);
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.tool = Tool::Brush;
    app.ui.color_panel.mode = ColorPanelMode::ColorWheel;
    app.run("tools.setColors", json!({ "foreground": [0.22, 0.56, 0.84, 1.0], "background": [0.95, 0.78, 0.34, 1.0] })).expect("colors");
    app.run("tools.setBrush", json!({ "preset": "Ink Pen", "brush": { "size": 16.0, "opacity": 0.92 } })).expect("brush");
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

fn setup_active_corpse_round(app: &mut PhotocraftApp, submitted: bool) {
    let names = ["Maya", "Alex", "Sam"];
    let members: Vec<MemberView> =
        names.iter().enumerate().map(|(i, name)| MemberView { participant: make_participant(i as u8, name), connected: true, ready: true }).collect();
    let actor = members[0].participant.clone();
    let game = GameId::new(&"7".repeat(32)).expect("game id");
    let assignment = Assignment { id: AssignmentId { game, chain: 2, round: 1 }, player: actor.id, project: ProjectId::new(&hex32(501)).expect("project") };
    let seam_asset = AssetRef { hash: AssetHash::new(&hex64(201)).expect("hash"), bytes: 2048 };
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
            reference: Some(Reference::Seam { image: seam_asset, width: CORPSE_WIDTH, height: SEAM_HEIGHT, source_height: None }),
            background: None,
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
    app.ui.komaphone.home_open = false;
    app.session.open_room_draft().expect("open room draft");
    app.session.flush_local_projects(Duration::from_secs(20)).expect("flush room draft");
    assert_eq!(app.session.active().expect("room draft").doc.size.height, BAND_HEIGHT);
    for stroke in [
        json!({"points": [[445, 0], [445, 80], [375, 110], [375, 410]], "size": 10, "color": [0.20, 0.24, 0.34, 1.0], "seed": 31}),
        json!({"points": [[579, 0], [579, 80], [649, 110], [649, 410]], "size": 10, "color": [0.20, 0.24, 0.34, 1.0], "seed": 32}),
        json!({"points": [[375, 110], [649, 110]], "size": 10, "color": [0.76, 0.58, 0.30, 1.0], "seed": 33}),
        json!({"points": [[460, 220], [512, 170], [564, 220], [512, 270], [460, 220]], "size": 12, "color": [0.22, 0.66, 0.56, 1.0], "seed": 34}),
    ] {
        let _ = app.session.execute("paint.stroke", stroke);
    }
    let _ = app.session.flush_local_projects(Duration::from_secs(20));
    if submitted {
        app.session.rooms.status.room.as_mut().expect("room").assignment.as_mut().expect("assignment").submitted = true;
    }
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

fn setup_world_studio(app: &mut PhotocraftApp, tool: WorldTool, with_review: bool, with_unseen: bool, active_layer: u8) {
    let owner = OwnerId::new(&hex32(0x1000)).expect("owner");
    let dev = WorldDeviceId::new(&hex32(0x2000)).expect("device");
    let cid = CanvasId::new(&hex32(0xA001)).expect("canvas");
    let mut world = WorldState::new(cid, owner, "Weekend Mural".into()).expect("world state");
    let mut op = 1u128;
    let layer_names = [
        ("Background Wash", 0.95_f32, true),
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
    let peer_alex = OwnerId::new(&hex32(0x1100)).expect("peer profile");
    let peer_alex_dev = WorldDeviceId::new(&hex32(0x2100)).expect("peer device");
    for (idx, (layer, pts, size, color)) in [
        (1u8, vec![[-340.0, -70.0], [340.0, -70.0]], 220.0, [0.46, 0.72, 0.94, 1.0]),
        (2, vec![[-340.0, 75.0], [-80.0, 20.0], [140.0, 55.0], [340.0, 30.0]], 140.0, [0.22, 0.62, 0.44, 1.0]),
        (3, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0]], 44.0, [0.86, 0.36, 0.24, 1.0]),
        (4, vec![[-140.0, -15.0], [140.0, -15.0]], 22.0, [0.95, 0.78, 0.28, 1.0]),
        (5, vec![[-180.0, 55.0], [0.0, -95.0], [180.0, 55.0], [-180.0, 55.0]], 7.0, [0.14, 0.17, 0.24, 1.0]),
        (6, vec![[190.0, -110.0], [192.0, -110.0]], 68.0, [0.98, 0.88, 0.44, 1.0]),
    ]
    .into_iter()
    .enumerate()
    {
        // Attribute the last 3 strokes to collaborator Alex so `with_unseen` / `with_review` have
        // genuine remote unseen edits for the top-bar `N new` badge (`S-01`).
        let (author, device) = if idx >= 3 { (peer_alex, peer_alex_dev) } else { (owner, dev) };
        apply_world_op(&mut world, op, author, device, Edit::AddStroke { stroke: make_world_stroke(cid, op, author, layer, pts, size, color) });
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
    let end = world.revision;
    let world_arc = Arc::new(world);
    let mut people = vec![Person { profile: owner, display_name: "Maya".into() }];
    let mut members = vec![Member { profile: owner, owner: true }];
    let mut peers = Vec::new();
    for (idx, pname) in ["Alex", "Sam"].into_iter().enumerate() {
        let profile = OwnerId::new(&hex32(0x1100 + idx as u128)).expect("peer profile");
        let pdev = WorldDeviceId::new(&hex32(0x2100 + idx as u128)).expect("peer device");
        people.push(Person { profile, display_name: pname.into() });
        members.push(Member { profile, owner: false });
        let offset = coordinates::point(&RegionKey::default(), [300.0 * (idx + 1) as f64, -120.0 * idx as f64]).expect("pt");
        let pcam = coordinates::target(cid, offset, 0, 1.0).expect("cam");
        peers.push(Peer { profile, device: pdev, camera: pcam, preview: vec![], cursor: None, stroke: None, expires_at_ms: u64::MAX, active_layer: 0 });
    }
    people.sort_by_key(|p| p.profile);
    let review = if with_review {
        Some(ReviewState {
            canvas: cid,
            viewer: owner,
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
        })
    } else if with_unseen {
        Some(ReviewState { canvas: cid, viewer: owner, baseline_revision: 1, reviewed_revision: end.saturating_sub(3), interval: None })
    } else {
        None
    };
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
        viewer: Viewer {
            camera: coordinates::home(cid),
            bookmarks: vec![Bookmark { name: "Main Arch".into(), camera: coordinates::home(cid) }],
            review,
            active_layer,
            hidden_layers: 0b1000_0001,
        },
        notice: None,
    });
    set_signed_in_profile(app, make_participant(0, "Maya"), true);
    app.ui.komaphone.enabled = true;
    app.ui.komaphone.home_open = false;
    app.ui.komaphone.studio_mode = true;
    app.ui.world.open = true;
    app.ui.world.sidebar_collapsed = false;
    app.ui.world.active_drawer = WorldDockTab::Draw;
    app.ui.world.tool = tool;
    app.run("tools.setColors", json!({ "foreground": [0.86, 0.36, 0.24, 1.0], "background": [0.95, 0.92, 0.82, 1.0] })).expect("colors");
    app.run("tools.setBrush", json!({ "preset": "Hard Round", "brush": { "size": 18.0, "opacity": 0.92, "hardness": 0.85 } })).expect("brush");
}

fn settle_world_visual(harness: &mut Wave5Harness) {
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
    for _ in 0..80 {
        harness.step();
        if harness.state().ui.world.message.is_some() || harness.state().session.worlds.error.is_some() {
            harness.state_mut().ui.world.message = None;
            harness.state_mut().session.worlds.error = None;
            harness.run_steps(4);
            if komaphone_workspace::control_rect(&harness.ctx, "world.toast").is_none() {
                break;
            }
        }
    }
    harness.state_mut().session.worlds.error = None;
    harness.state_mut().ui.world.message = None;
    harness.run_steps(2);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "world.toast").is_none(), "expected no transient toast after settling world visual");
}

fn setup_gallery_saved(app: &mut PhotocraftApp) -> ProjectId {
    app.ui.komaphone.home_open = false;
    app.ui.gallery.open = true;
    app.ui.gallery.section = GallerySection::Saved;
    app.ui.gallery.completed_filter = CompletedFilter::All;
    app.session.gallery.usage_bytes = (42.5_f64 * 1_048_576.0) as u64;
    app.session.gallery.quota_bytes = 200 * 1_048_576;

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
    let mut items: Vec<GalleryItem> =
        saved_titles.iter().enumerate().map(|(i, title)| make_gallery_item(10 + i as u64, title, "project", false, false)).collect();
    let _ = make_game_manifest(500, "Bouncing Cat Loop", Mode::Animation { rotations: 1 });
    items.push(make_gallery_item(500, "Bouncing Cat Loop", "animation", false, false));
    items.push(make_gallery_item(501, "Three-Headed Frog", "creature", false, false));
    items.push(make_gallery_item(600, "Unsaved Sketch", "project", true, false));
    items.push(make_gallery_item(700, "Old Thumbnail", "project", false, true));

    for (i, item) in items.iter().enumerate() {
        app.session.gallery.thumbnails.insert((item.id, item.draft), make_procedural_image(160, 160, i as u32));
    }
    let first_id = items[0].id;
    app.session.gallery.items = items;
    app.session.gallery.active = Some(Arc::new(make_project_manifest(10, "Sunlit Harbor")));
    app.session.gallery.active_draft = false;
    app.session.gallery.image = Some(make_procedural_image(360, 260, 0));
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
    set_signed_in_profile(app, make_participant(0, "Maya"), true);
    first_id
}

// ========================================================================= 1. All 14 Themes: Tokens & Disabled Buttons

fn assert_button_rect_recessed(shapes: &[egui::epaint::ClippedShape], btn_rect: Rect, kind: ThemeKind, id: &str, t: &Tokens, forbid_accent_border: bool) {
    let rects: Vec<(Rect, Color32, Color32)> = collect_rect_shapes(shapes)
        .into_iter()
        .filter(|(r, _, _)| (r.center() - btn_rect.center()).length() <= 2.0 && (r.width() - btn_rect.width()).abs() <= 4.0)
        .collect();
    assert!(!rects.is_empty(), "{kind:?}: missing button rect for disabled `{id}` ({btn_rect:?})");
    for &(r, fill, stroke) in &rects {
        assert_ne!(fill, t.primary_bg, "{kind:?}: disabled `{id}` painted primary_bg ({r:?})");
        assert_ne!(fill, t.danger, "{kind:?}: disabled `{id}` painted danger fill ({r:?})");
        assert_ne!(stroke, t.danger, "{kind:?}: disabled `{id}` painted danger stroke ({r:?})");
        if forbid_accent_border {
            assert_ne!(stroke, t.accent_border, "{kind:?}: disabled `{id}` painted accent_border ({r:?})");
        }
    }
}

fn assert_gallery_disabled_buttons_recessed(kind: ThemeKind, t: &Tokens) {
    let (mut harness, _tmp) = build_harness(HarnessCfg { theme: kind, ..Default::default() }, |app| {
        setup_gallery_saved(app);
    });
    assert!(!harness.state().session.is_enabled("komaphone.gallery.openEditable"), "{kind:?}: expected openEditable disabled without local storage");
    let btn_rect = require_rect(&harness.ctx, LOGICAL_SIZE, "gallery.editInWorkroom");
    let shapes = harness.output().shapes.clone();
    assert_button_rect_recessed(&shapes, btn_rect, kind, "gallery.editInWorkroom", t, true);

    // `Confirm delete` and `Confirm empty` (danger) when gallery storage is unavailable also use recessed fill/border.
    let trash_id = ProjectId::new(&hex32(700)).expect("trash id");
    {
        let app = harness.state_mut();
        app.ui.gallery.section = GallerySection::Trash;
        app.session.gallery.active = Some(Arc::new(make_project_manifest(700, "Old Thumbnail")));
        app.session.gallery.active_draft = false;
    }
    harness.run_steps(2);
    {
        let app = harness.state_mut();
        app.ui.gallery.confirm_delete = Some((trash_id, false));
        app.ui.gallery.confirm_empty_trash = true;
    }
    harness.run_steps(4);
    assert!(!harness.state().session.is_enabled("komaphone.gallery.delete"), "{kind:?}: expected delete disabled without local gallery");
    assert!(!harness.state().session.is_enabled("komaphone.gallery.emptyTrash"), "{kind:?}: expected emptyTrash disabled without local gallery");
    let del_shapes = harness.output().shapes.clone();
    for id in ["komaphone.gallery.delete", "komaphone.gallery.emptyTrash"] {
        let del_rect = require_rect(&harness.ctx, LOGICAL_SIZE, id);
        assert_button_rect_recessed(&del_shapes, del_rect, kind, id, t, false);
    }
}

#[test]
fn all_14_themes_success_and_disabled_button_invariants() {
    assert_eq!(ThemeKind::ALL.len(), 14, "expected 14 registered themes");

    let mut min_success_ui = (f32::INFINITY, ThemeKind::Pro, "");
    let mut min_cta = (f32::INFINITY, ThemeKind::Pro, false, false);
    let mut min_soft = (f32::INFINITY, ThemeKind::Pro);
    let mut min_disabled_text = (f32::INFINITY, ThemeKind::Pro);

    for kind in ThemeKind::ALL {
        let t = Tokens::for_kind(kind);
        assert_eq!(semantic_emerald(&t), t.success, "{kind:?}: semantic_emerald must delegate to tokens.success");

        for (surface, bg) in [("card", t.card), ("chrome", t.chrome), ("dock", t.dock), ("field", t.field)] {
            let r = contrast_ratio(t.success, bg);
            if r < min_success_ui.0 {
                min_success_ui = (r, kind, surface);
            }
            assert!(r >= 3.0, "{kind:?}: success {:?} vs {surface} {bg:?} contrast {r:.2} < 3.0", t.success);
        }

        for (hovered, pressed) in [(false, false), (true, false), (false, true)] {
            let fill = t.success_cta_fill(hovered, pressed);
            let r = contrast_ratio(t.success_text, fill);
            if r < min_cta.0 {
                min_cta = (r, kind, hovered, pressed);
            }
            assert!(r >= 4.5, "{kind:?}: success_text vs success_cta_fill({hovered},{pressed}) contrast {r:.2} < 4.5");
        }

        let soft_r = contrast_ratio(t.success_soft_text, t.success_soft);
        if soft_r < min_soft.0 {
            min_soft = (soft_r, kind);
        }
        assert!(soft_r >= 4.5, "{kind:?}: success_soft_text vs success_soft contrast {soft_r:.2} < 4.5");

        assert_ne!(t.field, t.primary_bg, "{kind:?}: disabled recessed field must differ from primary_bg");
        assert_ne!(t.field_border, t.danger, "{kind:?}: disabled border must differ from danger");
        let dis_r = contrast_ratio(t.text_dim, t.field);
        if dis_r < min_disabled_text.0 {
            min_disabled_text = (dis_r, kind);
        }
        // WCAG 2 exempts inactive/disabled controls from 4.5:1; still require >= 3.0:1 readability
        // on the recessed `field` surface across all 14 themes (SolarizedDark `base00` on `base03` is 3.61:1).
        assert!(dis_r >= 3.0, "{kind:?}: recessed disabled text_dim {:?} vs field {:?} contrast {dis_r:.2} < 3.0", t.text_dim, t.field);

        assert_gallery_disabled_buttons_recessed(kind, &t);
    }

    assert_eq!(Tokens::for_kind(ThemeKind::ProMedium).success, Color32::from_rgb(0x42, 0xBD, 0x7F));
    assert_eq!(Tokens::for_kind(ThemeKind::ProLightGray).success, Color32::from_rgb(0x0E, 0x60, 0x2D));
    eprintln!(
        "wave5 tokens min contrast: success_ui={:.2} ({:?}/{}), cta={:.2} ({:?} h={} p={}), soft={:.2} ({:?}), disabled_text_dim={:.2} ({:?})",
        min_success_ui.0,
        min_success_ui.1,
        min_success_ui.2,
        min_cta.0,
        min_cta.1,
        min_cta.2,
        min_cta.3,
        min_soft.0,
        min_soft.1,
        min_disabled_text.0,
        min_disabled_text.1
    );
}

// ========================================================================= 2. Cross-Theme Render, Layout, AccessKit & Contrast

fn assert_caption_clearance(ctx: &egui::Context, size: Vec2, id: &str, label: &str) {
    let r = require_rect(ctx, size, id);
    let caption_left = size.x - WINDOWS_CAPTION_WIDTH;
    assert!(r.right() <= caption_left + 0.5, "{label}: `{id}` hits Windows caption buttons: {r:?} vs caption_left={caption_left}");
}

fn check_home_hub(harness: &Wave5Harness, size: Vec2, label: &str) -> BTreeMap<String, Rect> {
    assert!(komaphone_workspace::is_home_active(harness.state()), "{label}: expected Home Hub active");
    assert_caption_clearance(&harness.ctx, size, "account.pill", label);
    assert_left_to_right(&harness.ctx, size, &["home.gallery", "account.pill"], 4.0);
    assert_left_to_right(&harness.ctx, size, &["home.quickJoin.input", "home.quickJoin.submit"], 4.0);
    assert_eq!(
        komaphone_workspace::control_rect(&harness.ctx, "home.room"),
        komaphone_workspace::control_rect(&harness.ctx, "home.party.start"),
        "{label}: home.party.start must alias home.room"
    );
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.party.join").is_none(), "{label}: home.party.join must be removed");
    assert_left_to_right(&harness.ctx, size, &["home.recent.0", "home.recent.1", "home.recent.2", "home.recent.3"], 8.0);
    assert_left_to_right(&harness.ctx, size, &["file.placeEmbedded", "workspace.advanced"], 4.0);
    assert!(komaphone_workspace::control_rect(&harness.ctx, "home.canvases").is_none(), "{label}: home.canvases must be removed");
    assert_no_pairwise_overlap(&harness.ctx, size, HOME_SIGNED_IN_IDS, &[]);
    assert!(
        harness.query_by_label("New Drawing").is_some() || harness.query_by_label("Solo Drawing").is_some(),
        "{label}: missing Solo Drawing AccessKit node"
    );
    assert!(harness.query_by_label("Gallery").is_some(), "{label}: missing Gallery AccessKit node");
    snapshot_rects(&harness.ctx, size, HOME_SIGNED_IN_IDS)
}

fn check_party_lobby(theme: ThemeKind) {
    let label = format!("party-lobby/{theme:?}");
    let maya = make_participant(0, "Maya");
    let alex = make_participant(1, "Alex");
    let (mut harness, _tmp) = build_harness(HarnessCfg { theme, with_local_projects: true, with_rooms: true, ..Default::default() }, {
        let maya = maya.clone();
        move |app| {
            set_signed_in_profile(app, maya, true);
            app.ui.rooms.open = true;
            app.ui.komaphone.home_open = false;
        }
    });
    assert_caption_clearance(&harness.ctx, LOGICAL_SIZE, "account.pill", &label);
    assert_left_to_right(&harness.ctx, LOGICAL_SIZE, &["rooms.home", "rooms.workroom", "account.pill"], 4.0);
    assert_left_to_right(&harness.ctx, LOGICAL_SIZE, &["rooms.mode.animation", "rooms.mode.corpse"], 4.0);
    assert_left_to_right(&harness.ctx, LOGICAL_SIZE, &["rooms.join.link", "rooms.join.linkSubmit"], 4.0);
    assert_no_pairwise_overlap(
        &harness.ctx,
        LOGICAL_SIZE,
        &["rooms.mode.animation", "rooms.mode.corpse", "komaphone.room.create", "rooms.join.link", "rooms.join.linkSubmit"],
        &[],
    );
    assert!(komaphone_workspace::control_rect(&harness.ctx, "komaphone.room.join").is_none(), "{label}: komaphone.room.join must be removed");
    assert!(harness.query_by_label("Create room").is_some() || harness.query_by_role(Role::Button).is_some(), "{label}: missing AccessKit button");

    // In-room 2-player lobby.
    let room = RoomView {
        id: RoomId::new(&"a".repeat(32)).expect("room id"),
        revision: 3,
        epoch: 1,
        phase: Phase::Lobby,
        round: 0,
        mode: Mode::ExquisiteCorpse,
        timer_ms: Some(300_000),
        moderator: maya.id,
        members: vec![MemberView { participant: maya, connected: true, ready: false }, MemberView { participant: alex, connected: true, ready: true }],
        waiting: vec![],
        paused: None,
        deadline_ms: None,
        assignment: None,
        reveal: vec![],
    };
    harness.state_mut().session.rooms.status.room = Some(room);
    harness.run_steps(4);
    assert_no_pairwise_overlap(
        &harness.ctx,
        LOGICAL_SIZE,
        &["komaphone.room.ready", "komaphone.room.start", "komaphone.room.invite", "komaphone.room.leave"],
        &[],
    );
    assert!(komaphone_workspace::control_rect(&harness.ctx, "rooms.copyId").is_none(), "{label}: rooms.copyId must be removed");
    assert!(harness.query_by_role_and_label(Role::Button, "Ready").is_some(), "{label}: missing Ready button AccessKit node");
}

fn check_party_banner(theme: ThemeKind) {
    let label = format!("party-banner/{theme:?}");
    let (mut harness, _tmp) = build_harness(HarnessCfg { theme, with_local_projects: true, with_rooms: true, ..Default::default() }, |app| {
        setup_active_corpse_round(app, false);
    });
    for &id in PARTY_BANNER_IDS {
        let r = require_rect(&harness.ctx, LOGICAL_SIZE, id);
        assert!(r.top() >= 0.0 && r.bottom() <= PARTY_BANNER_HEIGHT + 0.5, "{label}: `{id}` outside 44px banner: {r:?}");
        assert_caption_clearance(&harness.ctx, LOGICAL_SIZE, id, &label);
    }
    assert_left_to_right(&harness.ctx, LOGICAL_SIZE, PARTY_BANNER_IDS, -0.05);
    assert!(harness.query_by_label("Submit Drawing").is_some(), "{label}: missing Submit Drawing AccessKit node");

    // Verify Submitted state badge renders cleanly without panics/clipping.
    harness.state_mut().session.rooms.status.room.as_mut().expect("room").assignment.as_mut().expect("assignment").submitted = true;
    harness.run_steps(4);
    assert!(harness.query_by_label("Submitted").is_some(), "{label}: missing Submitted AccessKit node");
}

fn check_world_studio_line(
    harness: &mut Wave5Harness,
    size: Vec2,
    label: &str,
    with_review: bool,
    contrast_issues: &mut Vec<String>,
) -> BTreeMap<String, Rect> {
    let t = Tokens::get(&harness.ctx);
    assert_caption_clearance(&harness.ctx, size, "account.pill", label);
    for &id in WORLD_HEADER_IDS {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.top() >= 0.0 && r.bottom() <= WORLD_HEADER_HEIGHT + 0.5, "{label}: `{id}` outside 44px header: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, WORLD_HEADER_IDS, 0.0);

    let mut rail: Vec<&str> = WORLD_TOOLS_STUDIO.to_vec();
    rail.extend_from_slice(WORLD_RAIL_EXTRAS);
    for &id in &rail {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= 0.0 && r.right() <= WORLD_LEFT_RAIL_WIDTH + 0.5, "{label}: rail `{id}` outside 44px: {r:?}");
        assert!(r.top() >= WORLD_HEADER_HEIGHT - 0.5 && r.bottom() <= size.y + 0.5, "{label}: rail `{id}` clipped vertically: {r:?}");
    }
    assert_no_pairwise_overlap(&harness.ctx, size, &rail, &[("world.color", "world.color.bg")]);

    let draw = require_rect(&harness.ctx, size, "world.drawing");
    for &id in WORLD_STUDIO_LINE_IDS {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= draw.left() - 0.5 && r.right() <= draw.right() + 0.5, "{label}: Studio Line `{id}` outside canvas: {r:?} vs {draw:?}");
        assert!(r.top() >= WORLD_HEADER_HEIGHT - 0.5 && r.top() < WORLD_HEADER_HEIGHT + 40.0, "{label}: Studio Line `{id}` not top-center: {r:?}");
    }
    assert_same_row(&harness.ctx, size, WORLD_STUDIO_LINE_IDS, 2.5);
    assert_left_to_right(&harness.ctx, size, WORLD_STUDIO_LINE_IDS, 0.0);

    let dock_left = size.x - WORLD_RIGHT_DOCK_WIDTH;
    for &id in WORLD_DOCK_TABS {
        let r = require_rect(&harness.ctx, size, id);
        assert!(r.left() >= dock_left - 1.0 && r.right() <= size.x + 0.5, "{label}: dock tab `{id}` outside 270px dock: {r:?}");
    }
    assert_left_to_right(&harness.ctx, size, WORLD_DOCK_TABS, 0.0);
    // In the stacked Draw dock at 720p, the 8 layers scroll inside the middle pane (top-down 7..=0).
    let mut visible_layers = 0usize;
    for layer_id in 0..8 {
        if komaphone_workspace::control_rect(&harness.ctx, &format!("world.layer.{layer_id}.select")).is_some() {
            for suffix in ["eye", "lock", "up", "down", "select"] {
                require_rect(&harness.ctx, size, &format!("world.layer.{layer_id}.{suffix}"));
            }
            visible_layers += 1;
        }
    }
    assert!(visible_layers >= 4, "{label}: expected at least 4 visible shared layers in stacked Draw dock, got {visible_layers}");

    let shapes = harness.output().shapes.clone();
    let texts = collect_text_samples(&shapes);
    let active_sel = require_rect(&harness.ctx, size, "world.layer.5.select");
    let active_bg = composite_over(t.accent_soft, t.dock);
    if let Some((txt, _, fg)) = texts.iter().find(|(s, r, _)| s == "Ink Lineart" && active_sel.expand(2.0).contains(r.center())) {
        let cr = contrast_ratio(*fg, active_bg);
        if cr < 4.5 {
            contrast_issues.push(format!("{label}: active layer `{txt}` fg={fg:?} on accent_soft/dock={active_bg:?} contrast={cr:.2} < 4.5"));
        }
    } else {
        panic!("{label}: missing `Ink Lineart` text sample in active layer row {active_sel:?}");
    }

    if let Some(badge_r) = komaphone_workspace::control_rect(&harness.ctx, "world.unseenBadge")
        && let Some((txt, _, fg)) = texts.iter().find(|(_, r, _)| badge_r.expand(2.0).contains(r.center()))
    {
        let bg = composite_over(t.accent_soft, t.chrome);
        let cr = contrast_ratio(*fg, bg);
        if cr < 4.5 {
            contrast_issues.push(format!("{label}: unseen badge `{txt}` fg={fg:?} on accent_soft/chrome={bg:?} contrast={cr:.2} < 4.5"));
        }
        let rev_r = require_rect(&harness.ctx, size, "world.revision");
        assert!(badge_r.right() <= rev_r.left() + 0.05, "{label}: world.revision must sit right of unseenBadge: {badge_r:?} vs {rev_r:?}");
    }
    let rev_r = require_rect(&harness.ctx, size, "world.revision");
    if let Some((txt, _, fg)) = texts.iter().find(|(_, r, _)| rev_r.expand(2.0).contains(r.center())) {
        let cr = contrast_ratio(*fg, t.chrome);
        if cr < 4.5 {
            contrast_issues.push(format!("{label}: revision label `{txt}` fg={fg:?} on chrome={:?} contrast={cr:.2} < 4.5", t.chrome));
        }
    } else {
        panic!("{label}: missing `Rev N` text sample inside {rev_r:?}");
    }

    if with_review {
        let pill = require_rect(&harness.ctx, size, "world.transport.pill");
        let zoom = require_rect(&harness.ctx, size, "world.zoom");
        let inter = pill.intersect(zoom);
        assert!(inter.width() <= 0.25 || inter.height() <= 0.25, "{label}: Review transport pill overlaps zoom: {pill:?} vs {zoom:?}");
        if let Some((txt, _, fg)) = texts.iter().find(|(s, r, _)| s == "Review" && pill.expand(4.0).contains(r.center())) {
            let bg = t.card;
            let cr = contrast_ratio(*fg, bg);
            if cr < 4.5 {
                contrast_issues.push(format!("{label}: transport `{txt}` label fg={fg:?} on card={bg:?} contrast={cr:.2} < 4.5"));
            }
        } else {
            panic!("{label}: missing `Review` label inside transport pill {pill:?}");
        }
    }

    assert!(harness.query_by_label("Draw").is_some(), "{label}: missing Draw tab AccessKit node");

    let mut snap_ids: Vec<&str> = Vec::new();
    snap_ids.extend_from_slice(WORLD_HEADER_IDS);
    snap_ids.extend_from_slice(WORLD_TOOLS_STUDIO);
    snap_ids.extend_from_slice(WORLD_STUDIO_LINE_IDS);
    snap_ids.extend_from_slice(WORLD_DOCK_TABS);
    snap_ids.extend_from_slice(&["world.drawing", "world.zoom", "world.hud.bookmarks"]);
    snapshot_rects(&harness.ctx, size, &snap_ids)
}

fn check_gallery(harness: &Wave5Harness, size: Vec2, first_id: ProjectId, label: &str, contrast_issues: &mut Vec<String>) -> BTreeMap<String, Rect> {
    let t = Tokens::get(&harness.ctx);
    let saved_ids: Vec<ProjectId> =
        harness.state().session.gallery.items.iter().filter(|i| !i.draft && !i.trashed && i.kind == "project").map(|i| i.id).collect();
    let card_rects: Vec<Rect> =
        saved_ids.iter().filter_map(|id| komaphone_workspace::control_rect(&harness.ctx, &format!("gallery.item.{}.original", id.as_str()))).collect();
    assert!(card_rects.len() >= 6, "{label}: expected >= 6 rendered saved cards, got {}", card_rects.len());
    for i in 0..card_rects.len() {
        assert!(card_rects[i].width() >= 171.5, "{label}: card {i} width < 172: {:?}", card_rects[i]);
        for j in (i + 1)..card_rects.len() {
            let inter = card_rects[i].intersect(card_rects[j]);
            assert!(inter.width() <= 0.25 || inter.height() <= 0.25, "{label}: overlapping cards {:?} vs {:?}", card_rects[i], card_rects[j]);
        }
    }
    let shapes = harness.output().shapes.clone();
    let texts = collect_text_samples(&shapes);
    let find_right = |needle: &str| {
        texts.iter().find(|(s, r, _)| r.left() > 800.0 && s == needle).map(|(_, r, _)| *r).unwrap_or_else(|| panic!("{label}: missing `{needle}` in inspector"))
    };
    let primary_r = find_right("Primary");
    let reuse_r = find_right("Creative reuse");
    let exports_r = find_right("Exports");
    assert!(primary_r.bottom() < reuse_r.top() && reuse_r.bottom() < exports_r.top(), "{label}: inspector misordered");

    let sel_card_id = format!("gallery.item.{}.original", first_id.as_str());
    let sel_rect = require_rect(&harness.ctx, size, &sel_card_id);
    let sel_bg = composite_over(t.accent_soft, t.card);
    if let Some((txt, _, fg)) = texts.iter().find(|(s, r, _)| s == "Sunlit Harbor" && sel_rect.expand(2.0).contains(r.center())) {
        let cr = contrast_ratio(*fg, sel_bg);
        if cr < 4.5 {
            contrast_issues.push(format!("{label}: selected card `{txt}` fg={fg:?} on accent_soft/card={sel_bg:?} contrast={cr:.2} < 4.5"));
        }
    }

    let edit_rect = require_rect(&harness.ctx, size, "gallery.editInWorkroom");
    let edit_bg = sample_bg_under(&shapes, edit_rect.center(), t.card);
    assert_ne!(edit_bg, t.primary_bg, "{label}: disabled Edit in Solo Drawing painted primary_bg");
    assert_caption_clearance(&harness.ctx, size, "account.pill", label);
    assert!(harness.query_by_role_and_label(Role::Button, "Saved (10)").is_some(), "{label}: missing Saved tab AccessKit node");

    snapshot_rects(&harness.ctx, size, &["account.pill", "gallery.storage", "gallery.editInWorkroom", "gallery.trash", "komaphone.gallery.remix"])
}

#[inline(never)]
fn check_world_edit_contrast(theme: ThemeKind, contrast_issues: &mut Vec<String>) {
    let (mut world_edit_h, _tmp) = build_harness(HarnessCfg { theme, ..Default::default() }, |app| {
        setup_world_studio(app, WorldTool::Line, false, true, 6);
        app.ui.world.tools.lock_width = true;
    });
    let t = Tokens::get(&world_edit_h.ctx);
    let edit_shapes = world_edit_h.output().shapes.clone();
    let edit_texts = collect_text_samples(&edit_shapes);
    let lock_r = require_rect(&world_edit_h.ctx, LOGICAL_SIZE, "world.brush.lockWidth");
    if let Some((txt, _, fg)) = edit_texts.iter().find(|(s, r, _)| s == "Size: Canvas" && lock_r.expand(2.0).contains(r.center())) {
        let bg = composite_over(t.accent_soft, t.card);
        let cr = contrast_ratio(*fg, bg);
        if cr < 4.5 {
            contrast_issues.push(format!("world/{theme:?}: lockWidth `{txt}` fg={fg:?} on accent_soft/card={bg:?} contrast={cr:.2} < 4.5"));
        }
    } else {
        panic!("world/{theme:?}: missing enabled locked `Size: Canvas` text in {lock_r:?}");
    }
    let active_pct_r = require_rect(&world_edit_h.ctx, LOGICAL_SIZE, "world.layer.6.select");
    if let Some((txt, _, fg)) =
        edit_texts.iter().find(|(s, r, _)| s == "65%" && (r.center().y - active_pct_r.center().y).abs() <= 6.0 && r.left() >= active_pct_r.right() - 2.0)
    {
        let bg = composite_over(t.accent_soft, t.dock);
        let cr = contrast_ratio(*fg, bg);
        if cr < 4.5 {
            contrast_issues.push(format!("world/{theme:?}: active layer pct `{txt}` fg={fg:?} on accent_soft/dock={bg:?} contrast={cr:.2} < 4.5"));
        }
    } else {
        panic!("world/{theme:?}: missing `65%` label on active layer 6 row");
    }
    let badge_r = require_rect(&world_edit_h.ctx, LOGICAL_SIZE, "world.unseenBadge");
    if let Some((txt, _, fg)) = edit_texts.iter().find(|(_, r, _)| badge_r.expand(2.0).contains(r.center())) {
        let bg = composite_over(t.accent_soft, t.chrome);
        let cr = contrast_ratio(*fg, bg);
        if cr < 4.5 {
            contrast_issues.push(format!("world/{theme:?}: unseen badge resting `{txt}` fg={fg:?} on accent_soft/chrome={bg:?} contrast={cr:.2} < 4.5"));
        }
    }
    world_edit_h.event(Event::PointerMoved(badge_r.center()));
    world_edit_h.run_steps(4);
    let hover_shapes = world_edit_h.output().shapes.clone();
    let hover_texts = collect_text_samples(&hover_shapes);
    if let Some((txt, _, fg)) = hover_texts.iter().find(|(_, r, _)| badge_r.expand(2.0).contains(r.center())) {
        let bg = sample_bg_under(&hover_shapes, badge_r.center(), t.chrome);
        let cr = contrast_ratio(*fg, bg);
        if cr < 4.5 {
            contrast_issues.push(format!("world/{theme:?}: unseen badge hovered `{txt}` fg={fg:?} on bg={bg:?} contrast={cr:.2} < 4.5"));
        }
    }
}

#[inline(never)]
fn check_solo_and_quickwheel_contrast(theme: ThemeKind, contrast_issues: &mut Vec<String>) {
    let (mut solo_h, _tmp) = build_harness(HarnessCfg { theme, ..Default::default() }, setup_solo_studio);
    let t = Tokens::get(&solo_h.ctx);
    let ctx = solo_h.ctx.clone();
    komaphone_quick_wheel::open(solo_h.state_mut(), &ctx, [520.0, 340.0], QuickWheelTarget::Document);
    solo_h.run_steps(24);
    let qw_shapes = solo_h.output().shapes.clone();
    let qw_texts = collect_text_samples(&qw_shapes);
    let ink_slot = (0..8)
        .map(|i| require_rect(&solo_h.ctx, LOGICAL_SIZE, &format!("quickWheel.slot.{i}")))
        .find(|r| qw_texts.iter().any(|(s, tr, _)| s == "Ink" && r.expand(2.0).contains(tr.center())))
        .unwrap_or_else(|| panic!("quickwheel/{theme:?}: missing active `Ink` slot"));
    if let Some((txt, _, fg)) = qw_texts.iter().find(|(s, r, _)| s == "Ink" && ink_slot.expand(2.0).contains(r.center())) {
        let bg = composite_over(t.accent_soft, t.card);
        let cr = contrast_ratio(composite_over(*fg, bg), bg);
        if cr < 4.5 {
            contrast_issues.push(format!("quickwheel/{theme:?}: active slot `{txt}` fg={fg:?} on accent_soft/card={bg:?} contrast={cr:.2} < 4.5"));
        }
    }
}

#[inline(never)]
fn check_world_hud_layer_contrast(theme: ThemeKind, contrast_issues: &mut Vec<String>) {
    let (mut wh_collapsed, _tmp) = build_harness(HarnessCfg { theme, ..Default::default() }, |app| {
        setup_world_studio(app, WorldTool::Brush, false, false, 5);
        app.ui.world.sidebar_collapsed = true;
    });
    let t = Tokens::get(&wh_collapsed.ctx);
    click_control(&mut wh_collapsed, LOGICAL_SIZE, "world.hud.layer");
    wh_collapsed.run_steps(20);
    let hud_sel = require_rect(&wh_collapsed.ctx, LOGICAL_SIZE, "world.layer.5.select");
    let hud_shapes = wh_collapsed.output().shapes.clone();
    let hud_texts = collect_text_samples(&hud_shapes);
    if let Some((txt, _, fg)) = hud_texts.iter().find(|(s, r, _)| s == "Ink Lineart" && hud_sel.expand(2.0).contains(r.center())) {
        let bg = composite_over(t.accent_soft, t.card);
        let cr = contrast_ratio(composite_over(*fg, bg), bg);
        if cr < 4.5 {
            contrast_issues.push(format!("world-hud-layers/{theme:?}: active layer `{txt}` fg={fg:?} on accent_soft/card={bg:?} contrast={cr:.2} < 4.5"));
        }
    } else {
        panic!("world-hud-layers/{theme:?}: missing `Ink Lineart` in HUD popover {hud_sel:?}");
    }
}

#[test]
fn cross_theme_render_layout_accesskit_and_contrast() {
    let mut contrast_issues = Vec::new();
    let first_id = ProjectId::new(&hex32(10)).expect("first");
    for theme in REPRESENTATIVE_THEMES {
        {
            let (home_h, _tmp) = build_harness(HarnessCfg { theme, ..Default::default() }, setup_signed_in_home);
            assert_eq!(Tokens::get(&home_h.ctx).kind, theme, "home theme mismatch");
            check_home_hub(&home_h, LOGICAL_SIZE, &format!("home/{theme:?}"));
        }
        check_party_lobby(theme);
        check_party_banner(theme);
        {
            let (mut world_h, _tmp) = build_harness(HarnessCfg { theme, ..Default::default() }, |app| {
                setup_world_studio(app, WorldTool::Line, true, true, 5);
            });
            assert_eq!(Tokens::get(&world_h.ctx).kind, theme, "world theme mismatch");
            check_world_studio_line(&mut world_h, LOGICAL_SIZE, &format!("world/{theme:?}"), true, &mut contrast_issues);
        }
        check_world_edit_contrast(theme, &mut contrast_issues);
        check_solo_and_quickwheel_contrast(theme, &mut contrast_issues);
        {
            let (gal_h, _tmp) = build_harness(HarnessCfg { theme, ..Default::default() }, |app| {
                let _ = setup_gallery_saved(app);
            });
            assert_eq!(Tokens::get(&gal_h.ctx).kind, theme, "gallery theme mismatch");
            check_gallery(&gal_h, LOGICAL_SIZE, first_id, &format!("gallery/{theme:?}"), &mut contrast_issues);
        }
        check_world_hud_layer_contrast(theme, &mut contrast_issues);
    }

    assert!(contrast_issues.is_empty(), "Found {} contrast issue(s):\n{}", contrast_issues.len(), contrast_issues.join("\n"));
}

// ========================================================================= 3. 1x–2x HiDPI Layout, Quick Wheel Clamping & Physical Dims

fn assert_quick_wheel_clamped_in_content_rect(ctx: &egui::Context, size: Vec2, label: &str) {
    let bounds = ctx.content_rect().shrink(4.0);
    let panel = require_rect(ctx, size, "quickWheel.panel");
    assert!(bounds.contains_rect(panel), "{label}: quickWheel.panel {panel:?} not strictly inside content_rect().shrink(4.0) {bounds:?}");
    for i in 0..8 {
        let r = require_rect(ctx, size, &format!("quickWheel.slot.{i}"));
        assert!(bounds.contains_rect(r), "{label}: slot.{i} {r:?} outside {bounds:?}");
    }
    for i in 0..6 {
        let r = require_rect(ctx, size, &format!("quickWheel.recent.{i}"));
        assert!(bounds.contains_rect(r), "{label}: recent.{i} {r:?} outside {bounds:?}");
    }
    for id in ["quickWheel.size", "quickWheel.opacity", "quickWheel.allBrushes"] {
        let r = require_rect(ctx, size, id);
        assert!(bounds.contains_rect(r), "{label}: `{id}` {r:?} outside {bounds:?}");
    }
}

#[test]
fn hidpi_1x_to_2x_layout_stability_quickwheel_clamping_and_physical_dims() {
    let _gpu = photocraft_testkit::gpu_lock();
    let scales: [(f32, u32, u32); 3] = [(1.0, 1280, 720), (1.5, 1920, 1080), (2.0, 2560, 1440)];
    let first_id = ProjectId::new(&hex32(10)).expect("first");
    let mut base_home: Option<BTreeMap<String, Rect>> = None;
    let mut base_studio: Option<BTreeMap<String, Rect>> = None;
    let mut base_world: Option<BTreeMap<String, Rect>> = None;
    let mut base_gallery: Option<BTreeMap<String, Rect>> = None;
    let mut unused_contrast = Vec::new();

    for (ppp, want_w, want_h) in scales {
        let tag = format!("{ppp}x");

        // 1) Home Hub + physical wgpu render dimension check.
        let (mut home_h, _tmp) = build_harness(HarnessCfg { ppp, wgpu: true, ..Default::default() }, setup_signed_in_home);
        assert!((home_h.ctx.pixels_per_point() - ppp).abs() < 0.01, "{tag}: unexpected pixels_per_point={}", home_h.ctx.pixels_per_point());
        let home_rects = check_home_hub(&home_h, LOGICAL_SIZE, &format!("hidpi-home/{tag}"));
        let img = home_h.render().expect("wgpu render home");
        assert_eq!((img.width(), img.height()), (want_w, want_h), "{tag}: physical screenshot dimensions mismatch");
        if let Some(ref base) = base_home {
            assert_rect_drift("home", ppp, base, &home_rects);
        } else {
            base_home = Some(home_rects);
        }

        // 2) Solo Studio + Quick Wheel opened near all 4 viewport corners & clamped inside content_rect().shrink(4.0).
        let (mut studio_h, _tmp) = build_harness(HarnessCfg { ppp, ..Default::default() }, setup_solo_studio);
        for &id in SOLO_HEADER_IDS {
            let r = require_rect(&studio_h.ctx, LOGICAL_SIZE, id);
            assert!(r.top() >= 0.0 && r.bottom() <= SOLO_HEADER_HEIGHT + 0.5, "hidpi-studio/{tag}: `{id}` outside header: {r:?}");
            assert_caption_clearance(&studio_h.ctx, LOGICAL_SIZE, id, &format!("hidpi-studio/{tag}"));
        }
        assert_left_to_right(&studio_h.ctx, LOGICAL_SIZE, SOLO_HEADER_IDS, -0.1);
        let mut rail: Vec<String> = komaphone_workspace::TOOLS.iter().map(|(_, lbl)| format!("tool.{lbl}")).collect();
        rail.extend(STUDIO_ACTION_IDS.iter().map(|s| (*s).to_owned()));
        rail.extend(["studio.color.fg", "studio.color.bg", "studio.color.swap"].into_iter().map(str::to_owned));
        let rail_refs: Vec<&str> = rail.iter().map(String::as_str).collect();
        for &id in &rail_refs {
            let r = require_rect(&studio_h.ctx, LOGICAL_SIZE, id);
            assert!(r.left() >= 0.0 && r.right() <= STUDIO_RAIL_WIDTH + 0.5, "hidpi-studio/{tag}: `{id}` outside 50px rail: {r:?}");
            assert!(
                r.top() >= SOLO_HEADER_HEIGHT + STUDIO_OPTIONS_HEIGHT - 0.5 && r.bottom() <= LOGICAL_SIZE.y - FOOTER_HEIGHT + 0.5,
                "hidpi-studio/{tag}: `{id}` clipped in rail: {r:?}"
            );
        }
        assert_no_pairwise_overlap(&studio_h.ctx, LOGICAL_SIZE, &rail_refs, &[("studio.color.fg", "studio.color.bg")]);
        assert_left_to_right(&studio_h.ctx, LOGICAL_SIZE, STUDIO_OPTIONS_IDS, 0.0);

        let mut studio_ids: Vec<&str> = Vec::new();
        studio_ids.extend_from_slice(SOLO_HEADER_IDS);
        studio_ids.extend_from_slice(&rail_refs);
        studio_ids.extend_from_slice(STUDIO_OPTIONS_IDS);
        let studio_rects = snapshot_rects(&studio_h.ctx, LOGICAL_SIZE, &studio_ids);
        if let Some(ref base) = base_studio {
            assert_rect_drift("studio", ppp, base, &studio_rects);
        } else {
            base_studio = Some(studio_rects);
        }

        // All 4 corners.
        for corner in [[20.0, 20.0], [LOGICAL_SIZE.x - 20.0, 20.0], [20.0, LOGICAL_SIZE.y - 20.0], [LOGICAL_SIZE.x - 20.0, LOGICAL_SIZE.y - 20.0]] {
            let ctx = studio_h.ctx.clone();
            komaphone_quick_wheel::open(studio_h.state_mut(), &ctx, corner, QuickWheelTarget::Document);
            studio_h.run_steps(4);
            assert_quick_wheel_clamped_in_content_rect(&studio_h.ctx, LOGICAL_SIZE, &format!("quickwheel/{tag}/{corner:?}"));
            studio_h.key_press(Key::Escape);
            studio_h.run_steps(2);
            assert!(!studio_h.state().ui.komaphone.quick_wheel.open, "{tag}: Escape must close Quick Wheel");
        }
        // Real right-click short tap over canvas center.
        let center = studio_h.state().last_canvas_rect.center();
        pointer_btn(&mut studio_h, center, PointerButton::Secondary, true, Modifiers::NONE);
        pointer_btn(&mut studio_h, center, PointerButton::Secondary, false, Modifiers::NONE);
        studio_h.run_steps(3);
        assert!(studio_h.state().ui.komaphone.quick_wheel.open, "{tag}: RMB tap must open Quick Wheel");
        assert_quick_wheel_clamped_in_content_rect(&studio_h.ctx, LOGICAL_SIZE, &format!("quickwheel/{tag}/rmb"));

        // 3) Shared Canvas Option B + WorldTool::Line.
        let (mut world_h, _tmp) = build_harness(HarnessCfg { ppp, ..Default::default() }, |app| {
            setup_world_studio(app, WorldTool::Line, false, false, 5);
        });
        let world_rects = check_world_studio_line(&mut world_h, LOGICAL_SIZE, &format!("hidpi-world/{tag}"), false, &mut unused_contrast);
        if let Some(ref base) = base_world {
            assert_rect_drift("world", ppp, base, &world_rects);
        } else {
            base_world = Some(world_rects);
        }

        // 4) Gallery 160x160 grid.
        let (gal_h, _tmp) = build_harness(HarnessCfg { ppp, ..Default::default() }, |app| {
            let _ = setup_gallery_saved(app);
        });
        let gal_rects = check_gallery(&gal_h, LOGICAL_SIZE, first_id, &format!("hidpi-gallery/{tag}"), &mut unused_contrast);
        if let Some(ref base) = base_gallery {
            assert_rect_drift("gallery", ppp, base, &gal_rects);
        } else {
            base_gallery = Some(gal_rects);
        }
    }
}

// ========================================================================= 4. Opt-In Offscreen wgpu Screenshot Capture (13 PNGs)

fn capture_png(
    out_dir: &Path,
    filename: &str,
    cfg: HarnessCfg,
    configure: impl FnOnce(&mut PhotocraftApp) + 'static,
    after_init: impl FnOnce(&mut Wave5Harness),
) {
    let want_w = (cfg.size.x * cfg.ppp).round() as u32;
    let want_h = (cfg.size.y * cfg.ppp).round() as u32;
    let (mut harness, _tmp) = build_harness(HarnessCfg { wgpu: true, ..cfg }, configure);
    after_init(&mut harness);
    let img = harness.render().unwrap_or_else(|e| panic!("wgpu render {filename}: {e}"));
    assert_eq!((img.width(), img.height()), (want_w, want_h), "{filename}: expected {want_w}x{want_h}, got {}x{}", img.width(), img.height());
    let path = out_dir.join(filename);
    img.save(&path).unwrap_or_else(|e| panic!("save {}: {e}", path.display()));
}

#[test]
fn wave5_visual_screenshots_when_dir_requested() {
    let Ok(dir) = std::env::var("KOMAPHONE_WAVE5_SCREENSHOT_DIR") else {
        return;
    };
    let _gpu = photocraft_testkit::gpu_lock();
    let out_dir = PathBuf::from(dir);
    std::fs::create_dir_all(&out_dir).expect("create screenshot output dir");

    // 1. home-pro-dark-1280x720.png
    capture_png(&out_dir, "home-pro-dark-1280x720.png", HarnessCfg { theme: ThemeKind::Pro, ..Default::default() }, setup_signed_in_home, |_| {});

    // 1b. home-signed-out-theme-popover-1280x720.png (Account pill popover w/ 14 themes)
    capture_png(
        &out_dir,
        "home-signed-out-theme-popover-1280x720.png",
        HarnessCfg { theme: ThemeKind::Pro, ..Default::default() },
        |app| {
            app.ui.komaphone.enabled = true;
            app.ui.komaphone.home_open = true;
            app.ui.komaphone.home_gallery_requested = true;
        },
        |harness| {
            click_control(harness, LOGICAL_SIZE, "account.pill");
            harness.run_steps(6);
        },
    );

    // 1c. studio-solo-pro-dark-1280x720.png (Studio-only header & options bar with Brush Settings (F5))
    capture_png(&out_dir, "studio-solo-pro-dark-1280x720.png", HarnessCfg { theme: ThemeKind::Pro, ..Default::default() }, setup_solo_studio, |_| {});

    // 2. home-pro-light-1280x720.png
    capture_png(&out_dir, "home-pro-light-1280x720.png", HarnessCfg { theme: ThemeKind::ProLight, ..Default::default() }, setup_signed_in_home, |_| {});

    // 3. home-breeze-dark-1280x720.png
    capture_png(&out_dir, "home-breeze-dark-1280x720.png", HarnessCfg { theme: ThemeKind::BreezeDark, ..Default::default() }, setup_signed_in_home, |_| {});

    // 4. world-pro-dark-line-1280x720.png
    capture_png(
        &out_dir,
        "world-pro-dark-line-1280x720.png",
        HarnessCfg { theme: ThemeKind::Pro, ..Default::default() },
        |app| setup_world_studio(app, WorldTool::Line, false, true, 5),
        settle_world_visual,
    );

    // 5. world-pro-light-1280x720.png
    capture_png(
        &out_dir,
        "world-pro-light-1280x720.png",
        HarnessCfg { theme: ThemeKind::ProLight, ..Default::default() },
        |app| setup_world_studio(app, WorldTool::Brush, false, true, 5),
        settle_world_visual,
    );

    // 6. world-classic-1280x720.png (Layers dock + active Review transport pill + unseen badge + non-100% active layer check)
    capture_png(
        &out_dir,
        "world-classic-1280x720.png",
        HarnessCfg { theme: ThemeKind::Classic, ..Default::default() },
        |app| setup_world_studio(app, WorldTool::Brush, true, true, 6),
        settle_world_visual,
    );

    // 7. gallery-pro-medium-disabled-1280x720.png
    capture_png(
        &out_dir,
        "gallery-pro-medium-disabled-1280x720.png",
        HarnessCfg { theme: ThemeKind::ProMedium, ..Default::default() },
        |app| {
            let _ = setup_gallery_saved(app);
        },
        |_| {},
    );

    // 8. gallery-pro-light-1280x720.png
    capture_png(
        &out_dir,
        "gallery-pro-light-1280x720.png",
        HarnessCfg { theme: ThemeKind::ProLight, ..Default::default() },
        |app| {
            let _ = setup_gallery_saved(app);
        },
        |_| {},
    );

    // 9. party-banner-pro-dark-1280x720.png (Submit Drawing)
    capture_png(
        &out_dir,
        "party-banner-pro-dark-1280x720.png",
        HarnessCfg { theme: ThemeKind::Pro, with_local_projects: true, with_rooms: true, ..Default::default() },
        |app| setup_active_corpse_round(app, false),
        |_| {},
    );

    // 10. party-banner-pro-light-1280x720.png (Submit Drawing)
    capture_png(
        &out_dir,
        "party-banner-pro-light-1280x720.png",
        HarnessCfg { theme: ThemeKind::ProLight, with_local_projects: true, with_rooms: true, ..Default::default() },
        |app| setup_active_corpse_round(app, false),
        |_| {},
    );

    // 11. home-hidpi-2x-2560x1440.png (ProMedium 2.0x — also verifies calm #42BD7F status dot!)
    capture_png(
        &out_dir,
        "home-hidpi-2x-2560x1440.png",
        HarnessCfg { theme: ThemeKind::ProMedium, ppp: 2.0, ..Default::default() },
        setup_signed_in_home,
        |_| {},
    );

    // 12. studio-quickwheel-hidpi-2x-2560x1440.png (ProMedium 2.0x, Quick Wheel open)
    capture_png(
        &out_dir,
        "studio-quickwheel-hidpi-2x-2560x1440.png",
        HarnessCfg { theme: ThemeKind::ProMedium, ppp: 2.0, ..Default::default() },
        |app| {
            setup_solo_studio(app);
            let recents = [[0.22, 0.56, 0.84], [0.88, 0.36, 0.26], [0.24, 0.68, 0.48], [0.95, 0.76, 0.30], [0.58, 0.38, 0.78], [0.18, 0.20, 0.26]];
            for &rgb in recents.iter().rev() {
                komaphone_quick_wheel::record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
            }
        },
        |harness| {
            let c = harness.state().last_canvas_rect.center() + vec2(0.0, -36.0);
            pointer_btn(harness, c, PointerButton::Secondary, true, Modifiers::NONE);
            pointer_btn(harness, c, PointerButton::Secondary, false, Modifiers::NONE);
            harness.run_steps(24);
        },
    );

    // 13. world-hidpi-1_5x-1920x1080.png (ProMedium 1.5x)
    capture_png(
        &out_dir,
        "world-hidpi-1_5x-1920x1080.png",
        HarnessCfg { theme: ThemeKind::ProMedium, ppp: 1.5, ..Default::default() },
        |app| setup_world_studio(app, WorldTool::Line, false, true, 5),
        settle_world_visual,
    );
}
