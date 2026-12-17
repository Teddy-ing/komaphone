//! Shared canvases: controls and pointer presentation only. All durable changes
//! use the same engine commands as automation.
use crate::komaphone_stroke_draft::{CanvasFrameSample, DraftStroke, record_frame_sample};
pub(super) use crate::{PhotocraftApp, theme::Tokens};
pub(super) use egui::{Rect, Sense};
pub(super) use photocraft_engine::scene::{self, Camera, CanvasId, StrokeId, Viewport, shared::TourStop};
use serde::{Deserialize, Serialize};
pub(super) use serde_json::{Value, json};
use std::collections::VecDeque;

mod hud;
mod input;
mod layers_panel;
mod line;
mod modals;
mod panels;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod qol009_evidence;
#[cfg(not(target_arch = "wasm32"))]
mod render;
mod review;
mod thumbnails;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use render::Presentation;
pub(crate) fn sync_account_transition(app: &mut PhotocraftApp) {
    if app.ui.world.account != app.session.worlds.account {
        let had_account = app.ui.world.account.is_some();
        let preserve_pending_deep_link = !had_account && app.session.worlds.account.is_some();
        app.ui.world.cancel_gesture_for_switch();
        app.ui.world.account = app.session.worlds.account.clone();
        app.ui.world.selected = None;
        app.ui.world.name = WorldUi::default().name;
        app.ui.world.rename.clear();
        app.ui.world.bookmark = WorldUi::default().bookmark;
        if !preserve_pending_deep_link {
            app.ui.world.accept_code.clear();
            app.ui.world.pending_deep_link = None;
            app.ui.world.pending_invite_endpoint = None;
        }
        app.ui.world.invite_to = None;
        app.ui.world.tour_name = WorldUi::default().tour_name;
        app.ui.world.tour_stops.clear();
        app.ui.world.tour_edit = None;
        app.ui.world.export_path.clear();
        app.ui.world.export_tour = None;
        app.ui.world.source = None;
        app.ui.world.pending_create_canvas = None;
        app.ui.world.last_world_error = None;
        app.ui.world.renaming_layer = None;
        app.ui.world.layer_opacity_drag = None;
        app.ui.world.retained_visual_drafts.clear();
        app.ui.world.cursor_toast = None;
        app.ui.world.blender_active = false;
        app.ui.world.simple_dock_open = false;
        app.ui.world.canvas_gallery_open = false;
        app.ui.world.share_modal_open = false;
        #[cfg(not(target_arch = "wasm32"))]
        app.world_render.clear_live_blender();
        if !app.ui.world.unfinished() {
            app.ui.world.message = None;
        }
        app.ui.world.highlights = Default::default();
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prune(app: &mut PhotocraftApp, ctx: &egui::Context) {
    render::prune(app);
    thumbnails::prune(app, ctx);
    sync_account_transition(app);
}

/// Active tab inside the Shared Canvas hideable right dock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldDockTab {
    #[default]
    Layers,
    Colors,
    World,
}

pub use line::{WorldLineCap, WorldLineOptions, WorldLineStyle};

/// Active tool in the Shared Canvas workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorldTool {
    #[default]
    Brush,
    Pencil,
    Eraser,
    Blender,
    Fill,
    Line,
    Eyedropper,
    Pan,
}

/// Tool state for the Shared Canvas workspace.
/// Unknown fields from legacy persisted `CanvasUi` JSON are ignored so old `UiState`
/// files continue to deserialize cleanly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldToolState {
    pub brush_width: f64,
    pub color: [f32; 4],
    pub erase: bool,
    pub pan: bool,
    pub lock_width: bool,
    #[serde(skip)]
    pub frame_samples: VecDeque<CanvasFrameSample>,
    #[serde(skip)]
    previous_frame_time: Option<f64>,
}

impl Default for WorldToolState {
    fn default() -> Self {
        Self {
            brush_width: 5.0,
            color: [0.08, 0.12, 0.18, 1.0],
            erase: false,
            pan: false,
            lock_width: false,
            frame_samples: VecDeque::new(),
            previous_frame_time: None,
        }
    }
}

impl WorldToolState {
    /// Retain a bounded measurement ring without persisting transient timings.
    pub fn record_frame(&mut self, frame: u64, cpu_ms: f64, at_seconds: f64) {
        record_frame_sample(&mut self.frame_samples, &mut self.previous_frame_time, frame, cpu_ms, at_seconds);
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldUi {
    pub open: bool,
    pub sidebar_collapsed: bool,
    pub show_peer_labels: bool,
    #[serde(default)]
    pub active_drawer: WorldDockTab,
    #[serde(skip)]
    pub simple_dock_open: bool,
    #[serde(skip)]
    pub canvas_gallery_open: bool,
    #[serde(skip)]
    pub share_modal_open: bool,
    pub tool: WorldTool,
    pub fill_tolerance: u8,
    pub fill_expand: u8,
    pub fill_anti_alias: bool,
    pub fill_all_layers: bool,
    #[serde(default)]
    pub line: WorldLineOptions,
    pub tools: WorldToolState,
    #[serde(skip)]
    pub name: String,
    #[serde(skip)]
    pub rename: String,
    #[serde(skip)]
    pub bookmark: String,
    #[serde(skip)]
    pub invite_to: Option<scene::OwnerId>,
    #[serde(skip)]
    pub accept_code: String,
    #[serde(skip)]
    pub tour_name: String,
    #[serde(skip)]
    pub tour_stops: Vec<TourStop>,
    #[serde(skip)]
    pub tour_edit: Option<(scene::shared::TourId, u64)>,
    #[serde(skip)]
    pub source: Option<scene::world_protocol::GameMediaSource>,
    #[serde(skip)]
    pub export_path: String,
    pub export_width: u32,
    pub export_height: u32,
    pub export_fps: u32,
    #[serde(skip)]
    pub export_tour: Option<scene::shared::TourId>,
    #[serde(skip)]
    pub(crate) highlights: review::Highlights,
    #[serde(skip)]
    pub message: Option<String>,
    #[serde(skip)]
    pub(crate) close_prompt: bool,
    #[serde(skip)]
    pub(crate) close_approval: Option<crate::discard_ui::world_close::Approval>,
    #[serde(skip)]
    selected: Option<CanvasId>,
    #[serde(skip)]
    pub(crate) world_locked_width: Option<(u8, f64)>,
    #[serde(skip)]
    pub(crate) line_locked_width: Option<(u8, f64)>,
    #[serde(skip)]
    draft: Option<Box<Draft>>,
    #[serde(skip)]
    pub(crate) line_draft: Option<Box<line::LineDraft>>,
    #[serde(skip)]
    pan: Option<Pan>,
    #[serde(skip)]
    pub(crate) brush_resize: Option<WorldBrushResize>,
    #[serde(skip)]
    next_view_checkpoint: f64,
    #[serde(skip)]
    view_save_due: Option<f64>,
    #[serde(skip)]
    last_time: Option<f64>,
    #[serde(skip)]
    account: Option<photocraft_engine::worlds::Account>,
    #[serde(skip)]
    pub(crate) pending_create_canvas: Option<CanvasId>,
    #[serde(skip)]
    pub(crate) pending_deep_link: Option<crate::file_open::DeepLinkJoin>,
    #[serde(skip)]
    pub(crate) pending_invite_endpoint: Option<String>,
    #[serde(skip)]
    last_locked_brush_size: Option<f32>,
    #[serde(skip)]
    last_locked_line_weight: Option<f32>,
    #[serde(skip)]
    last_world_error: Option<String>,
    #[serde(skip)]
    pub(crate) blender_active: bool,
    #[serde(skip)]
    pub(crate) renaming_layer: Option<(u8, String)>,
    #[serde(skip)]
    pub(crate) layer_opacity_drag: Option<(u8, f32)>,
    #[serde(skip)]
    retained_visual_drafts: Vec<RetainedVisualDraft>,
    #[serde(skip)]
    pub(crate) cursor_toast: Option<(String, egui::Pos2, web_time::Instant)>,
    #[serde(skip)]
    pub(crate) history_backfill_key: Option<(u64, CanvasId, u64)>,
}

impl std::fmt::Debug for WorldUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorldUi")
            .field("open", &self.open)
            .field("sidebar_collapsed", &self.sidebar_collapsed)
            .field("show_peer_labels", &self.show_peer_labels)
            .field("active_drawer", &self.active_drawer)
            .field("simple_dock_open", &self.simple_dock_open)
            .field("canvas_gallery_open", &self.canvas_gallery_open)
            .field("share_modal_open", &self.share_modal_open)
            .field("tool", &self.tool)
            .field("accept_code", &"<redacted>")
            .field("selected", &self.selected)
            .field("pending_deep_link", &self.pending_deep_link)
            .field("pending_invite_endpoint", &self.pending_invite_endpoint)
            .field("close_prompt", &self.close_prompt)
            .finish_non_exhaustive()
    }
}
impl Default for WorldUi {
    fn default() -> Self {
        Self {
            open: false,
            sidebar_collapsed: false,
            show_peer_labels: true,
            active_drawer: WorldDockTab::Layers,
            simple_dock_open: false,
            canvas_gallery_open: false,
            share_modal_open: false,
            tool: WorldTool::Brush,
            fill_tolerance: 32,
            fill_expand: 1,
            fill_anti_alias: true,
            fill_all_layers: true,
            line: WorldLineOptions::default(),
            tools: Default::default(),
            name: "Our canvas".into(),
            rename: String::new(),
            bookmark: "A detail".into(),
            invite_to: None,
            accept_code: String::new(),
            tour_name: "A tour".into(),
            tour_stops: vec![],
            tour_edit: None,
            source: None,
            export_path: String::new(),
            export_width: 1024,
            export_height: 768,
            export_fps: 12,
            export_tour: None,
            highlights: Default::default(),
            message: None,
            close_prompt: false,
            close_approval: None,
            selected: None,
            world_locked_width: None,
            line_locked_width: None,
            draft: None,
            line_draft: None,
            pan: None,
            brush_resize: None,
            next_view_checkpoint: 0.0,
            view_save_due: None,
            last_time: None,
            account: None,
            pending_create_canvas: None,
            pending_deep_link: None,
            pending_invite_endpoint: None,
            last_locked_brush_size: None,
            last_locked_line_weight: None,
            last_world_error: None,
            blender_active: false,
            renaming_layer: None,
            layer_opacity_drag: None,
            retained_visual_drafts: Vec::new(),
            cursor_toast: None,
            history_backfill_key: None,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
struct RetainedVisualDraft {
    scope_gen: u64,
    draft: Box<Draft>,
}
#[derive(Clone, Debug, PartialEq)]
struct Draft {
    account: photocraft_engine::worlds::Account,
    id: StrokeId,
    layer: u8,
    stroke: DraftStroke,
    brush: Option<Box<scene::brush::StrokeBrush>>,
    preview_brush: Option<Box<scene::brush::StrokeBrush>>,
    samples: Vec<scene::brush::StrokeSample>,
    start_time: f64,
    last_screen: [f64; 2],
    last_tick_time: f64,
    drawing: bool,
    submitted: bool,
}
#[derive(Clone, Debug, PartialEq)]
struct Pan {
    camera: Camera,
    start: [f64; 2],
    button: egui::PointerButton,
}
/// Active `Alt+Right-drag` live brush resize gesture in the Shared Canvas workspace.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorldBrushResize {
    pub anchor: [f32; 2],
    pub start_size: f32,
    pub start_hardness: f32,
    pub vary_hardness: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DrawingSnapshot {
    draft: Option<Box<Draft>>,
}
impl WorldUi {
    pub(crate) fn unfinished(&self) -> bool {
        self.draft.is_some() || self.blender_active || self.line_draft.is_some()
    }
    /// True only while the pointer is actively extending an unsubmitted stroke, blender pass, or line.
    pub(crate) fn is_actively_drawing(&self) -> bool {
        self.is_drawing_draft() || self.blender_active || self.line_draft.is_some()
    }
    /// True only when an unfinished stroke is stranded (interrupted or failed
    /// to save) rather than actively being drawn or briefly awaiting its local
    /// SQLite commit. Used for visual control disabling so the chrome does not
    /// grey out and flash on every normal stroke while `unfinished()` still
    /// blocks clicks, shortcuts, and close-time exits.
    pub(crate) fn has_stranded_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| !draft.drawing && !draft.submitted)
    }
    pub(super) fn is_drawing_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.drawing)
    }
    pub(super) fn is_submitted_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| draft.submitted)
    }
    pub(crate) fn cancel_gesture_for_switch(&mut self) {
        self.pan = None;
        self.brush_resize = None;
        self.line_draft = None;
        self.blender_active = false;
        self.renaming_layer = None;
        self.layer_opacity_drag = None;
        self.retained_visual_drafts.clear();
        self.cursor_toast = None;
        if let Some(draft) = self.draft.as_mut() {
            draft.drawing = false;
            self.message = Some("An unfinished stroke is retained. Return to its original account and canvas to save it.".into());
        }
    }
    pub(crate) fn drawing_snapshot(&self) -> DrawingSnapshot {
        DrawingSnapshot { draft: self.draft.clone() }
    }
    pub(crate) fn prepare_close(&mut self) {
        self.cancel_gesture_for_switch();
    }
}

/// Non-default Komaphone local view preferences stored in `Preferences::komaphone_view`.
/// `Value::Null` when everything matches the defaults.
fn remembered_view_prefs(app: &PhotocraftApp) -> Value {
    let mut map = serde_json::Map::new();
    if app.ui.world.sidebar_collapsed {
        map.insert("worldSidebarCollapsed".into(), Value::Bool(true));
    }
    if !app.ui.world.show_peer_labels {
        map.insert("worldShowPeerLabels".into(), Value::Bool(false));
    }
    if map.is_empty() { Value::Null } else { Value::Object(map) }
}

/// Persist local Komaphone view preferences (shared-canvas sidebar collapse & collaborator name
/// label visibility) once the pointer is released. Never synced to the server or other users.
pub(crate) fn persist_view_prefs(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if ctx.input(|i| i.pointer.any_down()) {
        return;
    }
    let now = remembered_view_prefs(app);
    if app.session.prefs().komaphone_view != now {
        app.session.prefs.edit(|p| p.komaphone_view = now);
    }
}

/// Restore local Komaphone view preferences at launch; invalid or unexpected values keep defaults.
pub(crate) fn restore_view_prefs(app: &mut PhotocraftApp) {
    let saved = app.session.prefs().komaphone_view.clone();
    if !saved.is_null() && !saved.is_object() {
        log::warn!("Preferences: komaphoneView is not an object; using defaults");
        return;
    }
    if let Some(collapsed) = saved.get("worldSidebarCollapsed").and_then(Value::as_bool) {
        app.ui.world.sidebar_collapsed = collapsed;
    }
    if let Some(show_labels) = saved.get("worldShowPeerLabels").and_then(Value::as_bool) {
        app.ui.world.show_peer_labels = show_labels;
    }
}
pub(crate) fn can_retry_unfinished(app: &PhotocraftApp) -> bool {
    app.ui.world.draft.as_ref().is_some_and(|draft| {
        !draft.submitted
            && app.session.worlds.account.as_ref() == Some(&draft.account)
            && app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == draft.stroke.viewport.camera.canvas)
    })
}
pub(crate) fn retry_unfinished(app: &mut PhotocraftApp) {
    input::finish(app);
}
/// Whether the Shared Canvas right dock is currently visible for the active Simple or Studio mode.
/// Studio Mode honors `!sidebar_collapsed` (persisted); Simple Mode starts collapsed (`simple_dock_open == false`).
pub(crate) fn is_right_dock_visible(app: &PhotocraftApp) -> bool {
    if app.ui.komaphone.studio_mode { !app.ui.world.sidebar_collapsed } else { app.ui.world.simple_dock_open }
}

/// Show or hide the Shared Canvas right dock for the active Simple or Studio mode.
pub(crate) fn set_right_dock_visible(app: &mut PhotocraftApp, visible: bool) {
    if app.ui.komaphone.studio_mode {
        app.ui.world.sidebar_collapsed = !visible;
    } else {
        app.ui.world.simple_dock_open = visible;
    }
}

pub(super) fn run(app: &mut PhotocraftApp, id: &str, params: Value) -> bool {
    match app.run(id, params) {
        Ok(_) => {
            app.ui.world.message = None;
            true
        }
        Err(error) => {
            app.ui.world.message = Some(error);
            false
        }
    }
}
pub(super) fn remember(ui: &egui::Ui, id: &str, response: &egui::Response) {
    crate::komaphone_workspace::remember(ui, id, response);
}
pub(super) fn button(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, id: &str, params: Value, enabled: bool) {
    let response = ui.add_enabled(enabled && app.session.is_enabled(id), egui::Button::new(label));
    remember(ui, id, &response);
    if response.clicked() && (id == "komaphone.world.export.cancel" || !app.ui.world.unfinished()) {
        run(app, id, params);
    }
}
pub fn open(app: &mut PhotocraftApp) {
    if app.ui.canvas.has_uncommitted_drawing() {
        app.ui.canvas.message = Some("Save the unfinished local stroke before opening shared canvases.".into());
        return;
    }
    app.ui.world.open = true;
    app.ui.world.canvas_gallery_open = false;
    app.ui.world.share_modal_open = false;
    app.ui.canvas.open = false;
    app.ui.gallery.open = false;
    app.ui.rooms.open = false;
    app.ui.komaphone.home_open = false;
    if app.session.worlds.connected() {
        run(app, "komaphone.world.list", json!({}));
        run(app, "komaphone.world.people", json!({}));
    }
}
pub(crate) fn source_from_gallery_into(app: &mut PhotocraftApp, still: bool, target: Option<CanvasId>) {
    use photocraft_engine::party::{gallery::GalleryContent, room::RevealedEntry};
    let Some(manifest) = app.session.gallery.active.clone() else { return };
    let GalleryContent::Game { room } = &manifest.content else { return };
    let Some(game) = room.reveal.first().map(|entry| match entry {
        RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment.id.game,
    }) else {
        return;
    };
    let (Ok(room), Ok(game)) = (scene::shared::SourceId::new(room.id.as_str()), scene::shared::SourceId::new(game.as_str())) else { return };
    open(app);
    if app.ui.world.open {
        app.ui.world.source = Some(scene::world_protocol::GameMediaSource {
            room,
            game,
            chain: app.ui.gallery.chain,
            frame: still.then_some(u16::from(app.ui.gallery.frame)),
            fps: app.ui.gallery.fps,
            looping: app.ui.gallery.looping,
        });
        if let Some(canvas) = target
            && app.session.worlds.active.as_ref().map(|active| active.info.canvas) != Some(canvas)
        {
            run(app, "komaphone.world.open", json!({"canvas": canvas}));
        }
        if app.ui.world.source.is_some() {
            app.ui.world.active_drawer = WorldDockTab::World;
            set_right_dock_visible(app, true);
        }
    }
}
pub(crate) fn refresh_locked_width_from_brush(app: &mut PhotocraftApp) {
    let size = app.session.tools.brush.size;
    app.ui.world.last_locked_brush_size = Some(size);
    if app.ui.world.tools.lock_width
        && let Some(active) = app.session.worlds.active.as_ref()
    {
        let cam = &active.viewer.camera;
        app.ui.world.world_locked_width = Some((cam.region.depth, f64::from(size) / cam.zoom));
    } else if !app.ui.world.tools.lock_width {
        app.ui.world.world_locked_width = None;
    }
}

pub(super) fn sync_lock_width(app: &mut PhotocraftApp, idle: bool, lock_width: bool, changed: bool, size_changed: bool) {
    let brush_size_changed_externally = app.ui.world.last_locked_brush_size != Some(app.session.tools.brush.size);
    if idle && (changed || size_changed || (lock_width && (app.ui.world.world_locked_width.is_none() || brush_size_changed_externally))) {
        app.ui.world.tools.lock_width = lock_width;
        refresh_locked_width_from_brush(app);
        if !lock_width {
            app.ui.world.line_locked_width = None;
        }
    }
}

pub(crate) fn refresh_locked_line_width(app: &mut PhotocraftApp) {
    app.ui.world.line.sanitize();
    let size = app.ui.world.line.weight;
    app.ui.world.last_locked_line_weight = Some(size);
    if app.ui.world.tools.lock_width
        && let Some(active) = app.session.worlds.active.as_ref()
        && active.viewer.camera.zoom.is_finite()
        && active.viewer.camera.zoom > 0.0
    {
        let cam = &active.viewer.camera;
        app.ui.world.line_locked_width = Some((cam.region.depth, f64::from(size) / cam.zoom));
    } else if !app.ui.world.tools.lock_width {
        app.ui.world.line_locked_width = None;
    }
}

pub(super) fn sync_line_lock_width(app: &mut PhotocraftApp, idle: bool, lock_width: bool, changed: bool, size_changed: bool) {
    let changed_externally = app.ui.world.last_locked_line_weight != Some(app.ui.world.line.weight);
    if idle && (changed || size_changed || (lock_width && (app.ui.world.line_locked_width.is_none() || changed_externally))) {
        app.ui.world.tools.lock_width = lock_width;
        refresh_locked_line_width(app);
        if !lock_width {
            app.ui.world.world_locked_width = None;
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct OffscreenPeerIndicator {
    pub(super) device: scene::shared::DeviceId,
    pub(super) name: String,
    pub(super) camera: Camera,
    pub(super) pill_rect: Rect,
    pub(super) dir: egui::Vec2,
}

pub(super) fn offscreen_peer_indicators(app: &PhotocraftApp, ctx: &egui::Context, rect: Rect, view: &Viewport) -> Vec<OffscreenPeerIndicator> {
    if reviewing(app) || rect.width() < 48.0 || rect.height() < 48.0 {
        return Vec::new();
    }
    let mut out: Vec<OffscreenPeerIndicator> = Vec::new();
    for peer in &app.session.worlds.peers {
        if out.len() >= 8 {
            break;
        }
        if peer.camera.canvas != view.camera.canvas || app.session.worlds.account.as_ref().is_some_and(|account| account.device == peer.device) {
            continue;
        }
        let Some(world_pt) = peer.cursor.or_else(|| scene::coordinates::center(&peer.camera).ok()) else {
            continue;
        };
        let Ok([sx, sy]) = scene::coordinates::point_to_screen(view, world_pt) else {
            continue;
        };
        if !sx.is_finite() || !sy.is_finite() {
            continue;
        }
        let screen_pos = rect.min + egui::vec2(sx as f32, sy as f32);
        if rect.contains(screen_pos) {
            continue;
        }
        let delta = screen_pos - rect.center();
        let len = delta.length();
        if !len.is_finite() || len < 1.0 {
            continue;
        }
        let dir = delta / len;
        let full_name = panels::display_name(app, peer.profile);
        let short_name: String = if full_name.chars().count() > 14 {
            let prefix: String = full_name.chars().take(13).collect();
            format!("{prefix}…")
        } else {
            full_name.to_owned()
        };
        let text_w = ctx.fonts_mut(|f| f.layout_no_wrap(short_name.clone(), egui::FontId::proportional(11.5), egui::Color32::WHITE).size().x);
        let pill_w = (text_w + 30.0).clamp(48.0, 148.0);
        let pill_h = 22.0;
        let half_x = (rect.width() * 0.5 - pill_w * 0.5 - 6.0).max(1.0);
        let half_y = (rect.height() * 0.5 - pill_h * 0.5 - 6.0).max(1.0);
        let tx = if dir.x.abs() > 1e-5 { half_x / dir.x.abs() } else { f32::INFINITY };
        let ty = if dir.y.abs() > 1e-5 { half_y / dir.y.abs() } else { f32::INFINITY };
        let t = tx.min(ty);
        let min_cx = rect.left() + pill_w * 0.5 + 6.0;
        let max_cx = (rect.right() - pill_w * 0.5 - 6.0).max(min_cx);
        let min_cy = rect.top() + pill_h * 0.5 + 6.0;
        let max_cy = (rect.bottom() - pill_h * 0.5 - 6.0).max(min_cy);
        let mut center = rect.center() + dir * t;
        center.x = center.x.clamp(min_cx, max_cx);
        center.y = center.y.clamp(min_cy, max_cy);
        let tangent = egui::vec2(-dir.y, dir.x);
        for _ in 0..8 {
            let candidate = Rect::from_center_size(center, egui::vec2(pill_w, pill_h));
            if !out.iter().any(|existing| existing.pill_rect.expand(4.0).intersects(candidate)) {
                break;
            }
            center += tangent * (pill_h + 6.0);
            center.x = center.x.clamp(min_cx, max_cx);
            center.y = center.y.clamp(min_cy, max_cy);
        }
        let pill_rect = Rect::from_center_size(center, egui::vec2(pill_w, pill_h));
        out.push(OffscreenPeerIndicator { device: peer.device, name: short_name, camera: peer.camera.clone(), pill_rect, dir });
    }
    out
}

pub(super) fn fly_to_peer_camera(app: &mut PhotocraftApp, camera: &Camera) -> bool {
    let Some(active) = app.session.worlds.active.as_ref() else {
        return false;
    };
    if camera.canvas != active.info.canvas || scene::coordinates::validate_camera(camera).is_err() {
        return false;
    }
    let from = active.viewer.camera.clone();
    if scene::coordinates::flight(&from, camera, 0.5).is_err() {
        return false;
    }
    app.session.worlds.tour_playback = None;
    app.session.worlds.flight = Some(photocraft_engine::canvases::Flight { from, to: camera.clone(), elapsed: 0.0, duration: 1.0, paused: false });
    app.ui.world.message = None;
    true
}

/// Clears tracked hit-rects and closes popovers for all Shared Canvas chrome, dock, and modals.
pub(crate) fn forget_controls(ctx: &egui::Context) {
    hud::forget_hud_controls(ctx);
    panels::forget_dock_rects(ctx, true);
    modals::forget_modal_rects(ctx);
    line::clear_preview_cache(ctx);
}

/// Clears transient modal/draft flags and tracked hit-rects when Shared Canvases are closed.
pub(crate) fn clear_closed_state(app: &mut PhotocraftApp, ctx: &egui::Context) {
    app.ui.world.canvas_gallery_open = false;
    app.ui.world.share_modal_open = false;
    app.ui.world.line_draft = None;
    forget_controls(ctx);
}

pub fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if app.ui.world.close_prompt {
        ui.disable();
    }
    sync(app, ui);
    let tokens = Tokens::get(ui.ctx());
    hud::top_bar(app, ui);
    let has_canvas = app.session.worlds.connected() && app.session.worlds.active.is_some();
    if has_canvas {
        hud::left_tool_rail(app, ui);
        panels::right_dock(app, ui);
    } else {
        hud::forget_canvas_controls(ui.ctx());
        panels::forget_dock_rects(ui.ctx(), true);
    }
    let mut canvas_rect: Option<Rect> = None;
    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
        if app.session.worlds.connected() && app.session.worlds.active.is_some() {
            canvas_rect = Some(drawing_area(app, ui));
        } else {
            hud::disconnected_or_empty_state(app, ui);
        }
    });
    if let Some(rect) = canvas_rect {
        hud::floating_overlays(app, ui.ctx(), rect);
    } else {
        hud::floating_toast_only(app, ui.ctx(), ui.ctx().content_rect());
    }
    modals::show(app, ui.ctx());
    invite_preview_modal(app, ui.ctx());
    if !app.ui.world.open {
        clear_closed_state(app, ui.ctx());
    }
}

fn invite_preview_modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let Some(preview) = app.session.worlds.invite_preview.clone() else {
        crate::komaphone_workspace::forget_rects(ctx, ["world.invitePreview.join", "world.invitePreview.cancel"]);
        return;
    };
    let tokens = Tokens::get(ctx);
    let mut close_cancel = false;
    let mut do_join = false;
    let idle = !app.ui.world.unfinished();
    egui::Modal::new(egui::Id::unique("world-invite-preview")).show(ctx, |ui| {
        ui.set_min_width(340.0);
        ui.set_max_width(420.0);
        ui.heading("Join shared canvas");
        ui.add_space(6.0);
        ui.strong(&preview.name);
        ui.add_space(4.0);
        ui.label(format!("Owner: {}", preview.owner_label));
        let members_text = if preview.member_count == 1 { "1 member".to_owned() } else { format!("{} members", preview.member_count) };
        ui.label(format!("Members: {members_text}"));
        let endpoint = preview.endpoint.as_deref().or(app.ui.world.pending_invite_endpoint.as_deref()).unwrap_or("Connected service");
        ui.label(format!("Endpoint: {endpoint}"));
        if let (Some(requested), Some(active)) = (app.ui.world.pending_invite_endpoint.as_deref(), preview.endpoint.as_deref())
            && !requested.eq_ignore_ascii_case(active)
        {
            ui.add_space(4.0);
            ui.colored_label(tokens.warning, format!("Note: link specified {requested}; previewing via your signed-in endpoint {active}."));
        }
        let expires = crate::komaphone_time::format_unix_ms(preview.expires_at_ms);
        let exp_resp = ui.label(format!("Expires: {}", expires.display));
        if let Some(tooltip) = &expires.tooltip {
            exp_resp.on_hover_text(tooltip);
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let can_join = idle && !preview.code_or_token.is_empty();
            let join_resp = ui.add_enabled(can_join, egui::Button::new("Join"));
            remember(ui, "world.invitePreview.join", &join_resp);
            if join_resp.clicked() {
                do_join = true;
            }
            let cancel_resp = ui.button("Cancel");
            remember(ui, "world.invitePreview.cancel", &cancel_resp);
            if cancel_resp.clicked() {
                close_cancel = true;
            }
        });
    });
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        close_cancel = true;
    }
    if do_join {
        if run(app, "komaphone.world.accept", json!({"code_or_token": preview.code_or_token})) {
            app.ui.world.accept_code.clear();
            app.ui.world.pending_invite_endpoint = None;
        }
    } else if close_cancel {
        let _ = app.run("komaphone.world.previewInvite.cancel", json!({}));
        app.ui.world.pending_invite_endpoint = None;
    }
}
fn sync_pending_state(app: &mut PhotocraftApp) {
    sync_account_transition(app);
    let current_world_err = app.session.worlds.error.clone();
    if current_world_err.is_none()
        && let Some(prev) = app.ui.world.last_world_error.take()
        && app.ui.world.message.as_ref() == Some(&prev)
    {
        app.ui.world.message = None;
    } else {
        app.ui.world.last_world_error = current_world_err;
    }
    if let Some(created_canvas) = app.ui.world.pending_create_canvas {
        let confirmed = app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == created_canvas)
            || app.session.worlds.items.iter().any(|item| item.canvas == created_canvas);
        if confirmed {
            app.ui.world.name.clear();
            app.ui.world.pending_create_canvas = None;
        } else if app.session.worlds.error.is_some() {
            app.ui.world.pending_create_canvas = None;
        }
    }
    if app.session.worlds.connected()
        && let Some(join) = app.ui.world.pending_deep_link.take()
    {
        app.ui.world.accept_code = join.code_or_token.clone();
        app.ui.world.pending_invite_endpoint = join.endpoint.clone();
        run(app, "komaphone.world.previewInvite", json!({"code_or_token": join.code_or_token}));
    }
}

fn sync_review_history_backfill(app: &mut PhotocraftApp, ui: &egui::Ui) {
    let review_history_needed = app.session.worlds.active.as_ref().and_then(|active| {
        let interval = active.viewer.review.as_ref()?.interval.as_ref()?;
        (!active.canonical.has_full_history()).then_some((app.session.worlds.activation, active.info.canvas, interval.end_inclusive))
    });
    if let Some(key @ (_, canvas, _)) = review_history_needed {
        if app.ui.world.history_backfill_key != Some(key) && !app.session.worlds.worker_stopped() {
            app.ui.world.history_backfill_key = Some(key);
            if let Err(error) = app.session.world_ensure_full_history(canvas) {
                app.ui.world.message = Some(error.to_string());
            }
        }
        if app.session.worlds.world_history_loading(canvas) {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
        }
    } else if app.session.worlds.active.as_ref().is_none_or(|a| a.canonical.has_full_history() || a.viewer.review.as_ref().is_none_or(|r| r.interval.is_none()))
    {
        app.ui.world.history_backfill_key = None;
    }
}

fn sync(app: &mut PhotocraftApp, ui: &egui::Ui) {
    sync_pending_state(app);
    #[cfg(not(target_arch = "wasm32"))]
    input::poll_pending_blender(app, ui.ctx());
    #[cfg(not(target_arch = "wasm32"))]
    let cur_scope_gen = app.world_render.tile_manager_scope_gen();
    #[cfg(target_arch = "wasm32")]
    let cur_scope_gen = 0u64;
    let selected = app.session.worlds.active.as_ref().map(|a| a.info.canvas);
    if app.ui.world.selected != selected {
        app.ui.world.selected = selected;
        app.ui.world.rename = app.session.worlds.active.as_ref().map_or_else(String::new, |a| a.info.name.clone());
        app.ui.world.pan = None;
        app.ui.world.brush_resize = None;
        app.ui.world.line_draft = None;
        app.ui.world.view_save_due = None;
        app.ui.world.blender_active = false;
        app.ui.world.retained_visual_drafts.retain(|entry| Some(entry.draft.stroke.viewport.camera.canvas) == selected);
        app.ui.world.cursor_toast = None;
        #[cfg(not(target_arch = "wasm32"))]
        app.world_render.clear_live_blender();
        app.ui.world.renaming_layer = None;
        app.ui.world.layer_opacity_drag = None;
        if let Some(draft) = app.ui.world.draft.as_mut() {
            draft.drawing = false;
        }
        app.ui.world.tour_stops.clear();
        app.ui.world.tour_edit = None;
        app.ui.world.export_tour = None;
        app.ui.world.highlights = Default::default();
        app.ui.world.history_backfill_key = None;
        if selected.is_some() {
            run(app, "komaphone.world.members", json!({}));
            run(app, "komaphone.world.people", json!({}));
        }
    }
    if let Some(draft) = &app.ui.world.draft
        && app.session.worlds.account.as_ref() == Some(&draft.account)
    {
        let canvas = draft.stroke.viewport.camera.canvas;
        let in_display = app
            .session
            .worlds
            .active
            .as_ref()
            .is_some_and(|a| a.info.canvas == canvas && a.display.canvas == canvas && a.display.strokes.contains_key(&draft.id));
        if app.session.worlds.durable_strokes.contains(&(canvas, draft.id)) || in_display {
            if let Some(taken) = app.ui.world.draft.take() {
                #[cfg(not(target_arch = "wasm32"))]
                let rendered = app.world_render.rendered_scene_contains_stroke(canvas, taken.id);
                #[cfg(target_arch = "wasm32")]
                let rendered = true;
                if !rendered {
                    if app.ui.world.retained_visual_drafts.len() >= 16 {
                        app.ui.world.retained_visual_drafts.remove(0);
                    }
                    app.ui.world.retained_visual_drafts.push(RetainedVisualDraft { scope_gen: cur_scope_gen, draft: taken });
                }
            }
        } else if let Some(draft) = app.ui.world.draft.as_mut()
            && draft.submitted
            && !draft.drawing
            && (!app.session.worlds.has_pending_edits() || app.session.worlds.worker_stopped())
        {
            // No local edit remains in flight (and the stroke wasn't recorded in `durable_strokes`
            // or `display`), so even if a subsequent `Event::State` cleared `worlds.error`, drop
            // `submitted` so the draft surfaces honestly as stranded instead of wedging silently.
            draft.submitted = false;
        }
    }
    app.ui.world.retained_visual_drafts.retain(|entry| {
        let canvas = entry.draft.stroke.viewport.camera.canvas;
        let same_account = app.session.worlds.account.as_ref() == Some(&entry.draft.account);
        let same_canvas = app.session.worlds.active.as_ref().is_some_and(|a| a.info.canvas == canvas);
        let same_scope = entry.scope_gen == 0 || entry.scope_gen == cur_scope_gen;
        #[cfg(not(target_arch = "wasm32"))]
        let rendered = app.world_render.rendered_scene_contains_stroke(canvas, entry.draft.id);
        #[cfg(target_arch = "wasm32")]
        let rendered = true;
        same_account && same_canvas && same_scope && !rendered
    });
    let now = ui.input(|input| input.time);
    let delta = app.ui.world.last_time.replace(now).map_or(0.0, |last| (now - last).clamp(0.0, 0.25));
    let ms = (delta * 1000.0) as u64;
    let mut arrived = false;
    if app.session.worlds.tour_playback.is_some() {
        app.session.worlds.flight = None;
    }
    if let Some(flight) = app.session.worlds.flight.as_mut()
        && !flight.paused
    {
        flight.elapsed = (flight.elapsed + delta).min(flight.duration);
        let progress = if flight.duration > 0.0 { flight.elapsed / flight.duration } else { 1.0 };
        match scene::coordinates::flight(&flight.from, &flight.to, progress) {
            Ok(camera) => {
                if let Some(active) = app.session.worlds.active.as_mut() {
                    active.viewer.camera = camera;
                }
                arrived = progress >= 1.0;
            }
            Err(error) => {
                app.ui.world.message = Some(error.to_string());
                arrived = true;
            }
        }
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    if arrived {
        app.session.worlds.flight = None;
        if let Err(error) = app.session.world_save_view() {
            app.ui.world.message = Some(error.to_string());
        }
    }
    sync_review_history_backfill(app, ui);
    let review_interval = app.session.worlds.active.as_ref().and_then(|active| active.viewer.review.as_ref()).and_then(|review| review.interval.as_ref());
    #[cfg(not(target_arch = "wasm32"))]
    let review_ready = review_interval.is_some_and(|interval| app.world_render.review_settled_for(interval.end_inclusive, interval.position));
    #[cfg(target_arch = "wasm32")]
    let review_ready = true;
    let review_playing = review_interval.is_some_and(|interval| interval.playing);
    if review_playing {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
    }
    if let Some(active) = app.session.worlds.active.as_mut() {
        if let Some(review) = active.viewer.review.as_mut()
            && review.interval.is_some()
            && review_ready
            && let Err(error) = review.advance(ms, active.canonical.revision)
        {
            app.ui.world.message = Some(error.to_string());
        }
        if let Some(playback) = app.session.worlds.tour_playback.as_mut() {
            if let Some(tour) = active.display.tours.get(&playback.tour) {
                match playback.advance(tour, ms) {
                    Ok(frame) => active.viewer.camera = frame.camera,
                    Err(error) => {
                        playback.playing = false;
                        app.ui.world.message = Some(error.to_string());
                    }
                }
                if playback.playing {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
                }
            } else {
                app.session.worlds.tour_playback = None;
                app.ui.world.message = Some("This tour was removed. Your current view is unchanged.".into());
            }
        }
    }
    if now >= app.ui.world.next_view_checkpoint
        && app.session.worlds.view_needs_save()
        && app.session.worlds.active.as_ref().is_some_and(|active| active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some()))
    {
        app.ui.world.next_view_checkpoint = now + 0.5;
        if let Err(error) = app.session.world_save_view() {
            app.ui.world.message = Some(error.to_string());
        }
    }
    if let Some(due) = app.ui.world.view_save_due {
        if app.ui.world.pan.is_none() && now >= due {
            app.ui.world.view_save_due = None;
            if app.session.worlds.view_needs_save()
                && let Err(error) = app.session.world_save_view()
            {
                app.ui.world.message = Some(error.to_string());
            }
        } else {
            let wait = (due - now).clamp(0.016, 0.30);
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
    }
}
pub(super) fn active_layer_edit_error(app: &PhotocraftApp) -> Result<u8, &'static str> {
    let Some(active) = app.session.worlds.active.as_ref() else {
        return Err("Open a shared canvas first");
    };
    let layer = active.viewer.active_layer;
    if active.display.layers.get(usize::from(layer)).is_some_and(|l| l.locked) {
        return Err("Layer is locked");
    }
    if (active.viewer.hidden_layers & (1u8 << layer)) != 0 {
        return Err("This layer is hidden in your view");
    }
    Ok(layer)
}

pub(super) fn active_world_tool(app: &PhotocraftApp) -> crate::Tool {
    match app.ui.world.tool {
        WorldTool::Brush => crate::Tool::Brush,
        WorldTool::Pencil => crate::Tool::Pencil,
        WorldTool::Eraser => crate::Tool::Eraser,
        WorldTool::Blender => crate::Tool::Smudge,
        WorldTool::Fill => crate::Tool::PaintBucket,
        WorldTool::Line => crate::Tool::Line,
        WorldTool::Eyedropper => crate::Tool::Eyedropper,
        WorldTool::Pan => {
            if app.ui.world.tools.erase {
                crate::Tool::Eraser
            } else if app.ui.tool == crate::Tool::Pencil {
                crate::Tool::Pencil
            } else {
                crate::Tool::Brush
            }
        }
    }
}

pub(super) fn sync_world_tool(app: &mut PhotocraftApp) {
    // Keep legacy `tools.pan` / `tools.erase` flags synchronized with `WorldTool`.
    if app.ui.world.tools.pan && app.ui.world.tool != WorldTool::Pan {
        app.ui.world.tool = WorldTool::Pan;
    } else if !app.ui.world.tools.pan && app.ui.world.tool == WorldTool::Pan {
        app.ui.world.tool = if app.ui.world.tools.erase {
            WorldTool::Eraser
        } else if app.ui.tool == crate::Tool::Pencil {
            WorldTool::Pencil
        } else if app.ui.tool == crate::Tool::Line {
            WorldTool::Line
        } else {
            WorldTool::Brush
        };
    } else if app.ui.world.tool == WorldTool::Brush && app.ui.world.tools.erase {
        app.ui.world.tool = WorldTool::Eraser;
    } else if app.ui.world.tool == WorldTool::Brush && app.ui.tool == crate::Tool::Pencil {
        app.ui.world.tool = WorldTool::Pencil;
    } else if app.ui.world.tool == WorldTool::Brush && app.ui.tool == crate::Tool::Eraser {
        app.ui.world.tool = WorldTool::Eraser;
    }

    match app.ui.world.tool {
        WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser | WorldTool::Blender => {
            let wanted = active_world_tool(app);
            if app.ui.tool != wanted {
                crate::tool_memory::select(app, wanted);
            }
            crate::paint_mouse::sync_tool_brush(app);
            if app.ui.world.tool == WorldTool::Blender
                && app.session.tools.brush.smudge.is_none()
                && app.run("tools.setBrush", json!({"preset": "Blender Basic"})).is_err()
            {
                let before = app.session.tools.brush.clone();
                let mut after = before.clone();
                after.smudge = Some(photocraft_paint::SmudgeSettings::default());
                crate::brush_panel::commit(app, &before, &after);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = app.ui.world.tool == WorldTool::Eraser;
        }
        WorldTool::Fill => {
            if app.ui.tool != crate::Tool::PaintBucket {
                crate::tool_memory::select(app, crate::Tool::PaintBucket);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
        }
        WorldTool::Line => {
            if app.ui.tool != crate::Tool::Line {
                crate::tool_memory::select(app, crate::Tool::Line);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
            app.ui.world.line.sanitize();
        }
        WorldTool::Eyedropper => {
            if app.ui.tool != crate::Tool::Eyedropper {
                crate::tool_memory::select(app, crate::Tool::Eyedropper);
            }
            app.ui.world.tools.pan = false;
            app.ui.world.tools.erase = false;
        }
        WorldTool::Pan => {
            app.ui.world.tools.pan = true;
        }
    }
    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
    app.ui.world.tools.color = app.session.tools.foreground;
}

#[cfg(test)]
fn select_world_tool(app: &mut PhotocraftApp, tool: crate::Tool) {
    let kind = match tool {
        crate::Tool::Pencil => WorldTool::Pencil,
        crate::Tool::Eraser => WorldTool::Eraser,
        crate::Tool::Smudge => WorldTool::Blender,
        crate::Tool::PaintBucket => WorldTool::Fill,
        crate::Tool::Line => WorldTool::Line,
        crate::Tool::Eyedropper => WorldTool::Eyedropper,
        crate::Tool::Hand => WorldTool::Pan,
        _ => WorldTool::Brush,
    };
    select_world_tool_kind(app, kind);
}

pub(crate) fn select_world_tool_kind(app: &mut PhotocraftApp, tool: WorldTool) {
    app.ui.world.brush_resize = None;
    app.ui.world.line_draft = None;
    app.ui.world.tool = tool;
    app.ui.world.tools.pan = tool == WorldTool::Pan;
    app.ui.world.tools.erase = tool == WorldTool::Eraser;
    app.ui.world.message = None;
    match tool {
        WorldTool::Brush => {
            crate::tool_memory::select(app, crate::Tool::Brush);
            crate::paint_mouse::sync_tool_brush(app);
        }
        WorldTool::Pencil => {
            crate::tool_memory::select(app, crate::Tool::Pencil);
            crate::paint_mouse::sync_tool_brush(app);
        }
        WorldTool::Eraser => {
            crate::tool_memory::select(app, crate::Tool::Eraser);
            crate::paint_mouse::sync_tool_brush(app);
        }
        WorldTool::Blender => {
            crate::tool_memory::select(app, crate::Tool::Smudge);
            crate::paint_mouse::sync_tool_brush(app);
            if app.session.tools.brush.smudge.is_none() && app.run("tools.setBrush", json!({"preset": "Blender Basic"})).is_err() {
                let before = app.session.tools.brush.clone();
                let mut after = before.clone();
                after.smudge = Some(photocraft_paint::SmudgeSettings::default());
                crate::brush_panel::commit(app, &before, &after);
            }
        }
        WorldTool::Fill => {
            crate::brush_picker::close(&mut app.ui);
            crate::tool_memory::select(app, crate::Tool::PaintBucket);
        }
        WorldTool::Line => {
            crate::brush_picker::close(&mut app.ui);
            crate::tool_memory::select(app, crate::Tool::Line);
            app.ui.world.line.sanitize();
        }
        WorldTool::Eyedropper => {
            crate::tool_memory::select(app, crate::Tool::Eyedropper);
        }
        WorldTool::Pan => {}
    }
    sync_world_tool(app);
}

/// Keep Shared Canvas tool selection aligned when a user picks a preset from the Brush Picker popup:
/// picking a preset with `smudge.is_some()` activates `Blender`; picking a regular brush preset while
/// on `Blender` switches back to `Brush` without overwriting the outgoing tool's remembered brush.
pub(crate) fn on_world_preset_picked(app: &mut PhotocraftApp, outgoing_brush: &photocraft_paint::BrushSettings) {
    if !app.ui.world.open {
        return;
    }
    let picked_smudge = app.session.tools.brush.smudge.is_some();
    if picked_smudge && app.ui.world.tool != WorldTool::Blender {
        let chosen = app.session.tools.brush.clone();
        let preset_name = app.session.tools.current_preset.clone();
        app.session.tools.brush = outgoing_brush.clone();
        app.session.tools.brush_changed();
        select_world_tool_kind(app, WorldTool::Blender);
        app.session.tools.brush = chosen;
        app.session.tools.current_preset = preset_name;
        app.session.tools.brush_changed();
    } else if !picked_smudge && app.ui.world.tool == WorldTool::Blender {
        let chosen = app.session.tools.brush.clone();
        let preset_name = app.session.tools.current_preset.clone();
        app.session.tools.brush = outgoing_brush.clone();
        app.session.tools.brush_changed();
        select_world_tool_kind(app, WorldTool::Brush);
        app.session.tools.brush = chosen;
        app.session.tools.current_preset = preset_name;
        app.session.tools.brush_changed();
    }
    refresh_locked_width_from_brush(app);
}

pub(crate) const BLENDER_PRESET_BUTTONS: [(&str, &str, &str); 5] = [
    ("Blender Blur", "world.blender.preset.blur", "Blur mode — soft round tip that softens edges without pulling color"),
    ("Blender Basic", "world.blender.preset.basic", "Dulling mode — medium-soft round tip that mixes and softens neighboring colors"),
    ("Blender Knife Edge", "world.blender.preset.knifeEdge", "Smearing mode — crisp directional flat blade that pulls sharp paint ridges"),
    ("Blender Textured Soft", "world.blender.preset.texturedSoft", "Smearing mode — chalky paper-textured tip for soft organic blending"),
    ("Blender Rake", "world.blender.preset.rake", "Smearing mode — 5-bristle directional rake that streaks paint across strokes"),
];

#[cfg(test)]
pub(super) fn toolbar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    hud::left_tool_rail(app, ui);
    let avail = ui.available_rect_before_wrap();
    let canvas_rect = if avail.is_positive() { avail } else { ui.ctx().content_rect() };
    hud::floating_overlays(app, ui.ctx(), canvas_rect);
}
fn paint_world_brush_resize_hud(app: &PhotocraftApp, ui: &egui::Ui, rect: Rect, resize: WorldBrushResize) {
    let center = egui::pos2(resize.anchor[0], resize.anchor[1]);
    if !center.x.is_finite() || !center.y.is_finite() {
        return;
    }
    let is_line = app.ui.world.tool == WorldTool::Line;
    let (raw_size, raw_hardness, raw_opacity) = if is_line {
        (app.ui.world.line.weight, 1.0, app.ui.world.line.opacity)
    } else {
        let brush = &app.session.tools.brush;
        (brush.size, brush.hardness, brush.opacity)
    };
    let diameter = if raw_size.is_finite() { raw_size.clamp(1.0, photocraft_paint::MAX_BRUSH_SIZE) } else { 1.0 };
    let hardness = if raw_hardness.is_finite() { raw_hardness.clamp(0.0, 1.0) } else { 1.0 };
    let opacity = if raw_opacity.is_finite() { raw_opacity.clamp(0.0, 1.0) } else { 1.0 };
    let radius = (diameter * 0.5).clamp(1.0, 2048.0);
    let alpha = if resize.vary_hardness { 110 } else { ((opacity * 140.0).round() as u8).clamp(24, 160) };
    let tint = crate::color_picker_ui::parse_hex(&app.session.prefs().cursors.brush_preview_color).map_or(
        egui::Color32::from_rgba_unmultiplied(255, 0, 0, alpha),
        |c| {
            let chan = |v: f32| if v.is_finite() { (v.clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
            egui::Color32::from_rgba_unmultiplied(chan(c[0]), chan(c[1]), chan(c[2]), alpha)
        },
    );
    let painter = ui.painter_at(rect);
    crate::brush_resize::liquify_tip_preview(&painter, center, radius, hardness, tint);
    let [dark, light] = Tokens::cursor_outline();
    painter.circle_stroke(center, radius + 0.5, egui::Stroke::new(1.0, dark));
    painter.circle_stroke(center, radius, egui::Stroke::new(1.0, light));
    ui.ctx().set_cursor_icon(egui::CursorIcon::None);

    let size_label = if is_line { "Weight" } else { "Diameter" };
    let (vert_label, vert_value) =
        if resize.vary_hardness && !is_line { ("Hardness", (hardness * 100.0).round() as i64) } else { ("Opacity", (opacity * 100.0).round() as i64) };
    let text = format!("{size_label}: {} px · {vert_label}: {vert_value}%", diameter.round() as i64);
    let tokens = Tokens::get(ui.ctx());
    let readout_pos =
        if radius > 160.0 { ui.ctx().pointer_latest_pos().unwrap_or(center) + egui::vec2(16.0, 18.0) } else { center + egui::vec2(radius + 12.0, -10.0) };
    egui::Area::new(egui::Id::unique("world-brush-resize-readout"))
        .order(egui::Order::Tooltip)
        .fixed_pos(readout_pos)
        .interactable(false)
        .constrain(true)
        .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(tokens.card)
                .stroke(egui::Stroke::new(1.0, tokens.card_border))
                .corner_radius(tokens.radius_sm)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(text).size(11.5).color(tokens.text)).extend().selectable(false));
                });
        });
}
fn drawing_area(app: &mut PhotocraftApp, ui: &mut egui::Ui) -> Rect {
    let (rect, response) = ui.allocate_exact_size(ui.available_size().max(egui::vec2(1.0, 1.0)), Sense::click_and_drag());
    app.last_canvas_rect = rect;
    remember(ui, "world.drawing", &response);
    let Some(camera) = app.session.worlds.active.as_ref().map(|a| a.viewer.camera.clone()) else { return rect };
    let viewport = Viewport {
        camera,
        width: (rect.width().floor() as u32).clamp(1, scene::MAX_VIEW_SIDE),
        height: (rect.height().floor() as u32).clamp(1, scene::MAX_VIEW_SIDE),
    };
    input::pointer(app, ui, rect, &response, &viewport);
    let viewport = Viewport {
        camera: app.session.worlds.active.as_ref().map_or(viewport.camera, |a| a.viewer.camera.clone()),
        width: viewport.width,
        height: viewport.height,
    };
    #[cfg(not(target_arch = "wasm32"))]
    render::paint(app, ui, rect, &viewport);
    #[cfg(target_arch = "wasm32")]
    {
        let _ = viewport;
        ui.painter().rect_filled(rect, 0.0, egui::Color32::WHITE);
    }
    if app.ui.world.line_draft.is_some() {
        let preview_painter = ui.painter_at(rect);
        line::paint_preview(app, ui, &preview_painter, rect);
    } else {
        line::clear_preview_cache(ui.ctx());
    }
    if let Some(resize) = app.ui.world.brush_resize {
        paint_world_brush_resize_hud(app, ui, rect, resize);
    } else if response.hovered()
        || app.ui.world.pan.is_some()
        || app.ui.world.draft.as_ref().is_some_and(|d| d.drawing)
        || app.ui.world.line_draft.is_some()
        || app.ui.world.blender_active
    {
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let (space, alt_down) = ui.input(|i| (i.key_down(egui::Key::Space), i.modifiers.alt));
        let over_canvas_layer = hover_pos.is_some_and(|p| rect.contains(p) && ui.ctx().layer_id_at(p) == Some(response.layer_id));
        let over_pill = hover_pos
            .is_some_and(|p| over_canvas_layer && offscreen_peer_indicators(app, ui.ctx(), rect, &viewport).iter().any(|ind| ind.pill_rect.contains(p)));
        let quick_pick = alt_down
            && !app.ui.world.blender_active
            && app.ui.world.draft.is_none()
            && app.ui.world.line_draft.is_none()
            && matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Blender | WorldTool::Fill | WorldTool::Line);
        if over_pill {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        } else if app.ui.world.pan.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if app.ui.world.line_draft.as_ref().is_some_and(|d| d.reposition) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Move);
        } else if app.ui.world.tools.pan || (space && app.ui.world.line_draft.is_none()) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        } else if reviewing(app) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
        } else if app.ui.world.tool == WorldTool::Eyedropper || quick_pick {
            if let Some(pos) = hover_pos.filter(|_| over_canvas_layer) {
                let painter = ui.painter_at(rect);
                let icon = crate::tool_cursor::crosshair(&painter, pos, 6.0, 2.0);
                ui.ctx().set_cursor_icon(icon);
            } else {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
        } else if app.ui.world.tool == WorldTool::Fill {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        } else if app.ui.world.tool == WorldTool::Line {
            if let Some(pos) = hover_pos.filter(|_| over_canvas_layer || app.ui.world.line_draft.is_some()) {
                let painter = ui.painter_at(rect);
                let icon = crate::tool_cursor::crosshair(&painter, pos, 6.0, 0.0);
                ui.ctx().set_cursor_icon(icon);
            } else {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            }
        } else if let Some(pos) = hover_pos.filter(|_| over_canvas_layer) {
            let brush = &app.session.tools.brush;
            let cam = &viewport.camera;
            let stroke_width = if app.ui.world.tools.lock_width {
                app.ui
                    .world
                    .world_locked_width
                    .map_or(f64::from(brush.size) / cam.zoom, |(depth, local)| local * 100.0_f64.powi(i32::from(cam.region.depth) - i32::from(depth)))
            } else {
                f64::from(brush.size) / cam.zoom
            };
            let raw_radius = cam.zoom * stroke_width * 0.5;
            let screen_radius = if raw_radius.is_finite() { (raw_radius as f32).clamp(1.5, 2048.0) } else { 1.5 };
            let cur = app.session.prefs().cursors.clone();
            let painter = ui.painter_at(rect);
            let icon = if app.caps_lock || cur.painting == photocraft_engine::prefs::PaintingCursor::Precise {
                crate::tool_cursor::crosshair(&painter, pos, 6.0, 0.0)
            } else if cur.painting == photocraft_engine::prefs::PaintingCursor::Standard {
                egui::CursorIcon::Default
            } else {
                let xf = crate::canvas::ViewXform {
                    rect,
                    zoom: (screen_radius * 2.0) / brush.size.max(1e-3),
                    center: [0.0, 0.0],
                    flip: false,
                    rotation: 0.0,
                    aspect: 1.0,
                };
                let (dir, init_dir) = crate::brush_cursor::track_pointer_direction(
                    ui.ctx(),
                    egui::Id::unique("komaphone-world-brush-dir"),
                    Some(&xf),
                    pos,
                    app.ui.world.draft.as_ref().is_some_and(|d| d.drawing) || app.ui.world.blender_active,
                );
                let axes = crate::brush_cursor::pen_axes_with_direction(&xf, brush, app.stylus.sample(), dir, init_dir);
                crate::brush_cursor::cursor(
                    &painter,
                    pos,
                    brush,
                    screen_radius,
                    axes,
                    cur.painting == photocraft_engine::prefs::PaintingCursor::NormalTip,
                    cur.show_crosshair_in_brush_tip,
                )
            };
            ui.ctx().set_cursor_icon(icon);
        } else if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }
    }
    rect
}
pub fn shortcuts(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if ctx.egui_wants_keyboard_input() {
        return;
    }
    if app.ui.world.line_draft.is_some()
        && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape) || input.consume_key(egui::Modifiers::SHIFT, egui::Key::Escape))
    {
        app.ui.world.line_draft = None;
        ctx.request_repaint();
        return;
    }
    if app.ui.world.unfinished() || reviewing(app) {
        return;
    }
    let redo_shift = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL | egui::Modifiers::SHIFT, egui::Key::Z));
    let undo = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Z));
    let redo = ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Y));
    if undo {
        run(app, "komaphone.world.undo", json!({}));
    }
    if redo || redo_shift {
        run(app, "komaphone.world.redo", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::B)) {
        select_world_tool_kind(app, WorldTool::Brush);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::E)) {
        select_world_tool_kind(app, WorldTool::Eraser);
    }
    if app.ui.komaphone.studio_mode && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::M)) {
        select_world_tool_kind(app, WorldTool::Blender);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::G)) {
        select_world_tool_kind(app, WorldTool::Fill);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::U)) {
        select_world_tool_kind(app, WorldTool::Line);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::I)) {
        select_world_tool_kind(app, WorldTool::Eyedropper);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::X)) {
        app.ui.world.message = None;
        let _ = app.run("tools.swapColors", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::D)) {
        app.ui.world.message = None;
        let _ = app.run("tools.defaultColors", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::OpenBracket)) {
        if app.ui.world.tool != WorldTool::Line {
            app.ui.world.message = None;
            let _ = app.run("tools.decreaseBrushHardness", json!({}));
        }
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::OpenBracket)) {
        app.ui.world.message = None;
        if app.ui.world.tool == WorldTool::Line {
            app.ui.world.line.weight = line::step_line_weight(app.ui.world.line.weight, false);
            refresh_locked_line_width(app);
        } else {
            let _ = app.run("tools.decreaseBrushSize", json!({}));
        }
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::CloseBracket)) {
        if app.ui.world.tool != WorldTool::Line {
            app.ui.world.message = None;
            let _ = app.run("tools.increaseBrushHardness", json!({}));
        }
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::CloseBracket)) {
        app.ui.world.message = None;
        if app.ui.world.tool == WorldTool::Line {
            app.ui.world.line.weight = line::step_line_weight(app.ui.world.line.weight, true);
            refresh_locked_line_width(app);
        } else {
            let _ = app.run("tools.increaseBrushSize", json!({}));
        }
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F5)) {
        app.ui.panels.brush_settings = !app.ui.panels.brush_settings;
    }
}
pub(super) fn reviewing(app: &PhotocraftApp) -> bool {
    app.session.worlds.active.as_ref().is_some_and(|active| active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_tool_state_deserializes_legacy_canvas_ui_json_and_records_frames() {
        let legacy = json!({
            "open": true,
            "name": "Legacy",
            "rename": "Old",
            "bookmark_name": "Spot",
            "brush_width": 12.5,
            "color": [0.2, 0.4, 0.6, 1.0],
            "erase": true,
            "pan": false,
            "lock_width": true,
            "render_ms": 4.2,
            "drawn_paths": 10,
            "drawn_points": 200
        });
        let mut tools: WorldToolState = serde_json::from_value(legacy).unwrap();
        assert_eq!(tools.brush_width, 12.5);
        assert_eq!(tools.color, [0.2, 0.4, 0.6, 1.0]);
        assert!(tools.erase);
        assert!(!tools.pan);
        assert!(tools.lock_width);
        tools.record_frame(1, 3.0, 1.0);
        tools.record_frame(2, 4.0, 1.016);
        assert_eq!(tools.frame_samples.len(), 2);
        assert_eq!(tools.frame_samples[0].interval_ms, None);
        assert!((tools.frame_samples[1].interval_ms.unwrap() - 16.0).abs() < 1e-6);
    }

    fn test_account(tag: &str) -> photocraft_engine::worlds::Account {
        photocraft_engine::worlds::Account {
            endpoint: "https://komaphone.example.org".into(),
            profile: scene::OwnerId::new(&tag.repeat(32)).unwrap(),
            device: scene::shared::DeviceId::new(&"9".repeat(32)).unwrap(),
        }
    }

    fn run_prune_or_sync(app: &mut PhotocraftApp, ctx: &egui::Context) {
        #[cfg(not(target_arch = "wasm32"))]
        prune(app, ctx);
        #[cfg(target_arch = "wasm32")]
        {
            let _ = ctx;
            sync_account_transition(app);
        }
    }

    #[test]
    fn prune_account_transitions_preserve_signed_out_deep_link_and_isolate_account_switches() {
        let ctx = egui::Context::default();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.open_komaphone_uri("komaphone://join/ABCD-EFGH?endpoint=https%3A%2F%2Fkomaphone.example.org").unwrap();
        assert_eq!(app.ui.world.account, None);
        assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        assert_eq!(app.ui.world.pending_invite_endpoint.as_deref(), Some("https://komaphone.example.org"));
        assert_eq!(app.ui.world.pending_deep_link.as_ref().map(|j| j.code_or_token.as_str()), Some("ABCD-EFGH"));

        // None -> Some(account_a) must preserve pending deep link so sync_pending_state can preview it.
        let account_a = test_account("a");
        app.session.worlds.account = Some(account_a.clone());
        run_prune_or_sync(&mut app, &ctx);
        assert_eq!(app.ui.world.account, Some(account_a.clone()));
        assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        assert_eq!(app.ui.world.pending_invite_endpoint.as_deref(), Some("https://komaphone.example.org"));
        assert_eq!(app.ui.world.pending_deep_link.as_ref().map(|j| j.code_or_token.as_str()), Some("ABCD-EFGH"));

        // sync_pending_state immediately consumes pending_deep_link once connected.
        sync_pending_state(&mut app);
        assert!(app.ui.world.pending_deep_link.is_none());
        assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        assert_eq!(app.ui.world.pending_invite_endpoint.as_deref(), Some("https://komaphone.example.org"));

        // Some(account_a) -> Some(account_b) must clear all pending invite state (HIC-11 isolation).
        app.ui.world.pending_deep_link =
            Some(crate::file_open::DeepLinkJoin { code_or_token: "STALE-CODE".into(), endpoint: Some("https://komaphone.example.org".into()) });
        app.ui.world.accept_code = "STALE-CODE".into();
        app.ui.world.pending_invite_endpoint = Some("https://komaphone.example.org".into());
        let account_b = test_account("b");
        app.session.worlds.account = Some(account_b.clone());
        run_prune_or_sync(&mut app, &ctx);
        assert_eq!(app.ui.world.account, Some(account_b));
        assert!(app.ui.world.pending_deep_link.is_none());
        assert!(app.ui.world.pending_invite_endpoint.is_none());
        assert!(app.ui.world.accept_code.is_empty());

        // Some(account_b) -> None (sign out) must clear all pending invite state (HIC-11 isolation).
        app.ui.world.pending_deep_link =
            Some(crate::file_open::DeepLinkJoin { code_or_token: "SIGN-OUT1".into(), endpoint: Some("https://komaphone.example.org".into()) });
        app.ui.world.accept_code = "SIGN-OUT1".into();
        app.ui.world.pending_invite_endpoint = Some("https://komaphone.example.org".into());
        app.session.worlds.account = None;
        run_prune_or_sync(&mut app, &ctx);
        assert!(app.ui.world.account.is_none());
        assert!(app.ui.world.pending_deep_link.is_none());
        assert!(app.ui.world.pending_invite_endpoint.is_none());
        assert!(app.ui.world.accept_code.is_empty());
    }

    #[test]
    fn world_header_and_disconnected_fallback_fit_at_1280x720_without_overlap() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.custom_titlebar = true;
        app.ui.world.open = true;

        // Disconnected view across Pro (Krita-matte dark) and light themes.
        for kind in [crate::theme::ThemeKind::Pro, crate::theme::ThemeKind::BreezeDark, crate::theme::ThemeKind::ProLight] {
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            for _ in 0..2 {
                ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                    show(&mut app, ui);
                })
                .textures_delta
                .clear();
            }
            for id in [
                "world.home",
                "world.canvasMenu",
                "world.syncPill",
                "komaphone.mode.toggle",
                "world.share",
                "account.pill",
                "world.disconnected.signIn",
                "world.disconnected.localCanvases",
            ] {
                let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing {id} in {kind:?}"));
                assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720 in {kind:?}: {rect:?}");
            }
            let sign_in = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.signIn").unwrap();
            let local_btn = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.localCanvases").unwrap();
            assert!(local_btn.top() > sign_in.bottom(), "disconnected card CTAs must stack vertically: {sign_in:?} vs {local_btn:?}");
            assert!((sign_in.left() - local_btn.left()).abs() < 1.0, "disconnected card CTAs should align cleanly: {sign_in:?} vs {local_btn:?}");
            assert!(sign_in.width() <= 420.0, "disconnected card width must stay within 420px cap: {sign_in:?}");
            let sync_pill = crate::komaphone_workspace::control_rect(&ctx, "world.syncPill").unwrap();
            let toggle = crate::komaphone_workspace::control_rect(&ctx, "komaphone.mode.toggle").unwrap();
            let share = crate::komaphone_workspace::control_rect(&ctx, "world.share").unwrap();
            let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
            let (_, reserved_right) = crate::titlebar::reserved(&app, &ctx);
            assert!(sync_pill.right() <= toggle.left(), "left header controls must not collide with mode toggle: {sync_pill:?} vs {toggle:?}");
            assert!(toggle.right() <= share.left(), "mode toggle must sit cleanly left of Share: {toggle:?} vs {share:?}");
            assert!(share.right() <= pill.left(), "Share must sit cleanly left of account pill: {share:?} vs {pill:?}");
            assert!(
                pill.right() <= viewport.right() - reserved_right,
                "account pill must stay clear of caption buttons: {pill:?} (reserved_right={reserved_right})"
            );
        }

        // Verify clicking disconnected CTAs routes to the inline sign-in gate and local infinite canvases.
        let click_at = |app: &mut PhotocraftApp, ctx: &egui::Context, pos: egui::Pos2| {
            for pressed in [true, false] {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(viewport),
                        events: vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
                        ],
                        ..Default::default()
                    },
                    |ui| show(app, ui),
                )
                .textures_delta
                .clear();
            }
        };
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| show(&mut app, ui)).textures_delta.clear();
        }
        let card_sign_in = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.signIn").unwrap().center();
        click_at(&mut app, &ctx, card_sign_in);
        assert!(app.ui.account.modal_open);
        assert_eq!(app.ui.account.post_sign_in, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases));

        app.ui.account.modal_open = false;
        app.ui.account.post_sign_in = None;
        let card_local = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.localCanvases").unwrap().center();
        click_at(&mut app, &ctx, card_local);
        assert!(!app.ui.world.open);
        assert!(app.ui.canvas.open);
        app.ui.canvas.open = false;
        app.ui.world.open = true;

        // Connected empty state (no active canvas).
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        app.session.worlds.account = Some(test_account("1"));
        let empty_ctx = egui::Context::default();
        PhotocraftApp::setup_context(&empty_ctx, crate::theme::ThemeKind::Pro);
        for _ in 0..2 {
            empty_ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| show(&mut app, ui)).textures_delta.clear();
        }
        for id in ["world.empty.gallery", "world.name", "komaphone.world.create", "world.local"] {
            let rect = crate::komaphone_workspace::control_rect(&empty_ctx, id).unwrap_or_else(|| panic!("missing empty-state {id}"));
            assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720: {rect:?}");
        }

        // Tightest Option B header state: long name + Sync pill + N new badge + 6 remote peers (+N overflow) + Share + Account + captions.
        let canvas = scene::CanvasId::new(&"2".repeat(32)).unwrap();
        let mut world = scene::shared::WorldState::new(canvas, owner, "Very Long Collaborative Canvas Name".into()).unwrap();
        world.revision = 5;
        world.layers[0].name = "Detailed Foreground Lineart".into();
        world.layers[0].locked = true;
        let world = std::sync::Arc::new(world);
        for idx in 1..=6u8 {
            let profile = scene::OwnerId::new(&format!("b{idx:031x}")).unwrap();
            let device = scene::shared::DeviceId::new(&format!("a{idx:031x}")).unwrap();
            app.session.worlds.people.push(scene::world_protocol::Person { profile, display_name: format!("Artist {idx}") });
            app.session.worlds.peers.push(scene::world_protocol::Peer {
                profile,
                device,
                camera: scene::coordinates::home(canvas),
                preview: vec![],
                cursor: None,
                stroke: None,
                expires_at_ms: 1_900_000_000_000,
            });
        }
        app.session.worlds.people.sort_by_key(|p| p.profile);
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 5,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: std::sync::Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: Some(scene::shared::ReviewState { canvas, viewer: owner, baseline_revision: 1, reviewed_revision: 1, interval: None }),
                active_layer: 0,
                hidden_layers: 0b0000_0110,
            },
            notice: None,
        });
        app.ui.world.sidebar_collapsed = true;
        app.session.worlds.invite_preview = Some(photocraft_engine::worlds::InvitePreview {
            canvas,
            invite: scene::shared::OpId::new(&"3".repeat(32)).unwrap(),
            name: "Invited World".into(),
            owner_label: "Alice".into(),
            member_count: 3,
            expires_at_ms: 1_900_000_000_000,
            endpoint: Some("https://komaphone.example.org".into()),
            code_or_token: "ABCD-EFGH".into(),
        });
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                show(&mut app, ui);
            })
            .textures_delta
            .clear();
        }
        for id in ["world.home", "world.canvasMenu", "world.activeName", "world.syncPill", "world.unseenBadge", "world.peers", "world.share", "account.pill"] {
            let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing active header {id}"));
            assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720: {rect:?}");
        }
        let unseen = crate::komaphone_workspace::control_rect(&ctx, "world.unseenBadge").unwrap();
        let toggle = crate::komaphone_workspace::control_rect(&ctx, "komaphone.mode.toggle").unwrap();
        let peers = crate::komaphone_workspace::control_rect(&ctx, "world.peers").unwrap();
        let share = crate::komaphone_workspace::control_rect(&ctx, "world.share").unwrap();
        let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
        let (_, reserved_right) = crate::titlebar::reserved(&app, &ctx);
        assert!(unseen.right() <= toggle.left(), "tightest 1280px header must not collide with mode toggle: {unseen:?} vs {toggle:?}");
        assert!(toggle.right() <= peers.left(), "mode toggle must not collide with peer avatars: {toggle:?} vs {peers:?}");
        assert!(peers.right() <= share.left(), "peer avatars must not collide with Share: {peers:?} vs {share:?}");
        assert!(share.right() <= pill.left(), "Share must not collide with account pill: {share:?} vs {pill:?}");
        assert!(pill.right() <= viewport.right() - reserved_right, "account pill must stay clear of caption buttons: {pill:?}");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.invitePreview.join").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.invitePreview.cancel").is_some());
    }

    #[test]
    fn wave4_option_b_layout_rail_pills_alt_right_drag_and_debug_redacts_accept_code() {
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"2".repeat(32)).unwrap();
        let world = std::sync::Arc::new(scene::shared::WorldState::new(canvas, owner, "Parity Test".into()).unwrap());
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.world.open = true;
        app.session.worlds.account = Some(test_account("1"));
        app.session.worlds.active = Some(photocraft_engine::worlds::Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: std::sync::Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: photocraft_engine::worlds::Viewer {
                camera: scene::coordinates::home(canvas),
                bookmarks: vec![],
                review: None,
                active_layer: 0,
                hidden_layers: 0,
            },
            notice: None,
        });

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let run_frame = |app: &mut PhotocraftApp, time: f64, events: Vec<egui::Event>| {
            ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(time), events, ..Default::default() }, |ui| {
                show(app, ui);
            })
            .textures_delta
            .clear();
        };

        // 0. WorldDockTab defaults to Layers and serializes as snake_case.
        assert_eq!(WorldDockTab::default(), WorldDockTab::Layers);
        assert_eq!(serde_json::to_value(WorldDockTab::Colors).unwrap(), json!("colors"));
        assert_eq!(serde_json::from_value::<WorldDockTab>(json!("world")).unwrap(), WorldDockTab::World);

        // 1. Simple mode starts with right dock collapsed (~90% open canvas), hides Blender, and maps Blender -> Brush.
        app.ui.komaphone.studio_mode = false;
        assert!(!is_right_dock_visible(&app));
        select_world_tool_kind(&mut app, WorldTool::Blender);
        run_frame(&mut app, 0.05, vec![]);
        run_frame(&mut app, 0.10, vec![]);
        assert_eq!(app.ui.world.tool, WorldTool::Brush);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.tool.blender").is_none());
        let expected_top = crate::titlebar::bar_height(&app, &ctx, hud::HEADER_HEIGHT);
        let draw_simple = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
        assert!((draw_simple.left() - hud::LEFT_RAIL_WIDTH).abs() <= 0.5, "expected 44px left rail: {draw_simple:?}");
        assert!((draw_simple.top() - expected_top).abs() <= 0.5, "expected 44px header with zero stacked toolbar: {draw_simple:?}");
        assert!((draw_simple.width() - (1280.0 - hud::LEFT_RAIL_WIDTH)).abs() <= 0.5, "simple mode dock should stay hidden by default: {draw_simple:?}");
        for id in [
            "world.color",
            "world.color.bg",
            "world.color.swap",
            "komaphone.world.undo",
            "komaphone.world.redo",
            "world.brush.lockWidth",
            "world.lockWidth",
            "world.hud.layer",
            "world.activeLayerBadge",
            "world.hud.bookmarks",
            "komaphone.world.home",
            "world.zoom",
            "world.dimensions",
            "world.sidebar.toggle",
        ] {
            let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing simple-mode {id}"));
            assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720: {rect:?}");
        }
        let lock_rect = crate::komaphone_workspace::control_rect(&ctx, "world.brush.lockWidth").unwrap();
        let layer_rect = crate::komaphone_workspace::control_rect(&ctx, "world.hud.layer").unwrap();
        assert!(lock_rect.right() < layer_rect.left(), "simple pill must not overlap spatial HUD: {lock_rect:?} vs {layer_rect:?}");

        set_right_dock_visible(&mut app, true);
        assert!(is_right_dock_visible(&app));
        set_right_dock_visible(&mut app, false);
        assert!(!is_right_dock_visible(&app));

        // 2. Studio mode shows right dock, exposes Blender, keeps single floating top-center pill row (zero jump).
        app.ui.komaphone.studio_mode = true;
        assert!(is_right_dock_visible(&app));
        select_world_tool_kind(&mut app, WorldTool::Blender);
        run_frame(&mut app, 0.18, vec![]);
        run_frame(&mut app, 0.20, vec![]);
        assert_eq!(app.ui.world.tool, WorldTool::Blender);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.tool.blender").is_some());
        let draw_blender = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
        assert!((draw_simple.top() - draw_blender.top()).abs() < 0.01, "canvas top jumped: {draw_simple:?} vs {draw_blender:?}");
        let mut preset_top: Option<f32> = None;
        for (_, id, _) in BLENDER_PRESET_BUTTONS {
            let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing inline preset {id}"));
            assert!(viewport.contains_rect(rect), "preset {id} clipped: {rect:?}");
            let first = *preset_top.get_or_insert(rect.top());
            assert!((rect.top() - first).abs() < 0.5, "preset {id} wrapped onto a second row: {rect:?} vs top={first}");
        }
        let tune_rect = crate::komaphone_workspace::control_rect(&ctx, "world.blender.tune").expect("missing Tune button");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.blender.strength").is_none(), "tune sliders stay hidden inside popover until opened");

        for (t, pressed) in [(0.25, true), (0.27, false)] {
            let pos = tune_rect.center();
            run_frame(
                &mut app,
                t,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE },
                ],
            );
        }
        run_frame(&mut app, 0.29, vec![]);
        for id in hud::BLENDER_TUNE_CONTROL_IDS {
            assert!(crate::komaphone_workspace::control_rect(&ctx, id).is_some(), "missing tune control {id}");
        }

        // 3. Alt+Right-drag updates brush size and hardness without opening Quick Wheel and cancels cleanly.
        select_world_tool_kind(&mut app, WorldTool::Brush);
        app.session.tools.brush.size = 20.0;
        app.session.tools.brush.hardness = 0.5;
        app.session.prefs.edit(|p| p.tools.vary_round_brush_hardness_on_hud = true);
        let anchor = draw_blender.center();
        let dragged = anchor + egui::vec2(15.0, 40.0);
        run_frame(&mut app, 0.30, vec![egui::Event::PointerMoved(anchor)]);
        run_frame(
            &mut app,
            0.35,
            vec![
                egui::Event::PointerMoved(anchor),
                egui::Event::PointerButton { pos: anchor, button: egui::PointerButton::Secondary, pressed: true, modifiers: egui::Modifiers::ALT },
            ],
        );
        assert!(app.ui.world.brush_resize.is_some());
        assert!(!crate::komaphone_quick_wheel::should_block_canvas_press(&app), "Alt+Right-drag must not open Quick Wheel");
        run_frame(&mut app, 0.37, vec![egui::Event::PointerMoved(dragged)]);
        assert!((app.session.tools.brush.size - 50.0).abs() < 1e-4, "expected 50.0 px, got {}", app.session.tools.brush.size);
        assert!((app.session.tools.brush.hardness - 0.7).abs() < 1e-4, "expected 0.7, got {}", app.session.tools.brush.hardness);
        assert!((app.ui.world.tools.brush_width - 50.0).abs() < 1e-4);
        assert!(!app.ui.world.unfinished(), "Alt+Right-drag must not start a stroke draft");
        app.ui.world.cancel_gesture_for_switch();
        assert!(app.ui.world.brush_resize.is_none());

        // 4. WorldUi Debug and control::inspect continue to redact accept_code (HIC-09),
        //    while exposing Wave 4 WorldUi fields and registered HUD/dock/modal control IDs.
        app.ui.world.accept_code = "SECRET-INVITE-9999".into();
        let dbg = format!("{:?}", app.ui.world);
        assert!(!dbg.contains("SECRET-INVITE-9999"), "WorldUi Debug leaked accept_code: {dbg}");
        assert!(dbg.contains("<redacted>"), "WorldUi Debug missing redacted marker: {dbg}");
        let inspected = crate::control::inspect(&app, &ctx);
        let inspected_str = inspected.to_string();
        assert!(!inspected_str.contains("SECRET-INVITE-9999"), "inspect leaked accept_code");
        assert_eq!(inspected["world"]["active_drawer"], json!("layers"));
        assert_eq!(inspected["world"]["simpleDockOpen"], json!(false));
        assert_eq!(inspected["world"]["canvasGalleryOpen"], json!(false));
        assert_eq!(inspected["world"]["shareModalOpen"], json!(false));
        assert_eq!(inspected["world"]["rightDockVisible"], json!(true));
        for id in ["world.canvasMenu", "world.syncPill", "world.share", "world.dock.tab.layers", "world.hud.bookmarks", "world.layer.0.select"] {
            assert!(inspected["roomControls"].get(id).is_some(), "inspect roomControls missing {id}");
        }

        // 5. Leaving Shared Canvas (`world.open = false`) and `forget_controls` clear HUD, dock, layer, and modal hit-rects.
        app.ui.world.canvas_gallery_open = true;
        app.ui.world.share_modal_open = false;
        run_frame(&mut app, 0.40, vec![]);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.canvasGallery.close").is_some());
        app.ui.world.open = false;
        run_frame(&mut app, 0.45, vec![]);
        assert!(!app.ui.world.canvas_gallery_open);
        assert!(!app.ui.world.share_modal_open);
        for id in [
            "world.home",
            "world.canvasMenu",
            "world.syncPill",
            "world.share",
            "world.tool.brush",
            "world.hud.bookmarks",
            "world.dock.tab.layers",
            "world.section.layers",
            "world.layer.0.select",
            "world.canvasGallery.close",
            "world.drawing",
        ] {
            assert!(crate::komaphone_workspace::control_rect(&ctx, id).is_none(), "stale rect {id} remained after leaving Shared Canvas");
        }
    }
}
