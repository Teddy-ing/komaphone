//! Shared canvases: controls and pointer presentation only. All durable changes
//! use the same engine commands as automation.
use crate::komaphone_stroke_draft::{CanvasFrameSample, DraftStroke, record_frame_sample};
use crate::{PhotocraftApp, theme::Tokens};
use egui::{Rect, Sense};
use photocraft_engine::scene::{self, Camera, CanvasId, StrokeId, Viewport, shared::TourStop};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;

mod input;
mod layers_panel;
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

/// Active tool in the Shared Canvas workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorldTool {
    #[default]
    Brush,
    Pencil,
    Eraser,
    Blender,
    Fill,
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
    pub tool: WorldTool,
    pub fill_tolerance: u8,
    pub fill_expand: u8,
    pub fill_anti_alias: bool,
    pub fill_all_layers: bool,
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
    draft: Option<Box<Draft>>,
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
}

impl std::fmt::Debug for WorldUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorldUi")
            .field("open", &self.open)
            .field("sidebar_collapsed", &self.sidebar_collapsed)
            .field("show_peer_labels", &self.show_peer_labels)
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
            tool: WorldTool::Brush,
            fill_tolerance: 32,
            fill_expand: 1,
            fill_anti_alias: true,
            fill_all_layers: true,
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
            draft: None,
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
            last_world_error: None,
            blender_active: false,
            renaming_layer: None,
            layer_opacity_drag: None,
            retained_visual_drafts: Vec::new(),
            cursor_toast: None,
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
        self.draft.is_some() || self.blender_active
    }
    /// True only when an unfinished stroke is stranded (interrupted or failed
    /// to save) rather than actively being drawn or briefly awaiting its local
    /// SQLite commit. Used for visual control disabling so the chrome does not
    /// grey out and flash on every normal stroke while `unfinished()` still
    /// blocks clicks, shortcuts, and close-time exits.
    pub(crate) fn has_stranded_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(|draft| !draft.drawing && !draft.submitted)
    }
    pub(crate) fn cancel_gesture_for_switch(&mut self) {
        self.pan = None;
        self.brush_resize = None;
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
fn run(app: &mut PhotocraftApp, id: &str, params: Value) -> bool {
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
fn remember(ui: &egui::Ui, id: &str, response: &egui::Response) {
    crate::komaphone_workspace::remember(ui, id, response);
}
fn button(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, id: &str, params: Value, enabled: bool) {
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
    app.ui.canvas.open = false;
    app.ui.gallery.open = false;
    app.ui.rooms.open = false;
    app.ui.komaphone.home_open = false;
    if app.session.worlds.connected() {
        run(app, "komaphone.world.list", json!({}));
        run(app, "komaphone.world.people", json!({}));
    }
}
pub(crate) fn source_from_gallery(app: &mut PhotocraftApp, still: bool) {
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

struct WorldHeaderLayout {
    spacing: f32,
    heading: &'static str,
    name_max_w: f32,
    badge_max_w: f32,
    labels: &'static str,
}

fn world_header_layout(has_active: bool, collapsed_active: bool, width: f32) -> WorldHeaderLayout {
    let compact = has_active && width < 1400.0;
    let heading = match (collapsed_active, compact) {
        (true, true) => "Shared",
        (true, false) | (false, true) => "Shared Canvases",
        (false, false) => "Komaphone · Shared canvases",
    };
    WorldHeaderLayout {
        spacing: if compact { 5.0 } else { 6.0 },
        heading,
        name_max_w: if compact { 112.0 } else { 135.0 },
        badge_max_w: if compact { 110.0 } else { 130.0 },
        labels: if collapsed_active && compact { "Names" } else { "Collaborator names" },
    }
}

pub fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if app.ui.world.close_prompt {
        ui.disable();
    }
    sync(app, ui);
    let tokens = Tokens::get(ui.ctx());
    let (left, right) = crate::titlebar::reserved(app, ui.ctx());
    egui::Panel::top("world-heading")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), 42.0))
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(10, 0)))
        .show(ui, |ui| {
            let full = ui.max_rect();
            let has_active = app.session.worlds.active.is_some();
            let header = world_header_layout(has_active, app.ui.world.sidebar_collapsed && has_active, full.width());
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = header.spacing;
                ui.spacing_mut().button_padding.x = header.spacing;
                if left > 0.0 {
                    ui.add_space(left);
                }
                let visual_enabled = !app.ui.world.has_stranded_draft();
                let home_resp =
                    crate::komaphone_workspace::home_back_button(ui, visual_enabled).on_hover_text("Return to Komaphone Home without closing open drawings");
                remember(ui, "world.home", &home_resp);
                if home_resp.clicked() && !app.ui.world.unfinished() {
                    crate::komaphone_workspace::open_home(app);
                }
                ui.add(egui::Label::new(egui::RichText::new(header.heading).strong()).selectable(false));
                if app.ui.world.sidebar_collapsed
                    && let Some(active) = app.session.worlds.active.as_ref()
                {
                    ui.separator();
                    let active_name = active.info.name.as_str();
                    let name_resp = ui
                        .scope(|ui| {
                            ui.set_max_width(header.name_max_w);
                            ui.add(egui::Label::new(egui::RichText::new(active_name).strong().color(tokens.text)).selectable(false).truncate())
                        })
                        .inner
                        .on_hover_text(active_name);
                    remember(ui, "world.activeName", &name_resp);
                }
                let response = ui.add_enabled(visual_enabled, egui::Button::new("Solo Drawing")).on_hover_text("Return to Solo Drawing with open drawings");
                remember(ui, "world.return", &response);
                remember(ui, "workspace.workroom", &response);
                if response.clicked() && !app.ui.world.unfinished() {
                    crate::komaphone_workspace::open_workroom(app);
                }
                let response = ui.add_enabled(visual_enabled, egui::Button::new("Local Canvases")).on_hover_text("Open Local Infinite Canvases (offline)");
                remember(ui, "world.local", &response);
                if response.clicked() && !app.ui.world.unfinished() {
                    app.ui.world.open = false;
                    crate::komaphone_canvas::open(app);
                }
                ui.separator();
                let labels_resp = ui
                    .checkbox(&mut app.ui.world.show_peer_labels, header.labels)
                    .on_hover_text("Show or hide name labels above collaborator cursors and live previews (local view only)");
                remember(ui, "world.peerLabels", &labels_resp);
                if let Some((active_layer_id, layer_name, locked, active_hidden, hidden_mask)) = app.session.worlds.active.as_ref().map(|active| {
                    let layer_id = active.viewer.active_layer;
                    let layer = active.display.layers.get(usize::from(layer_id));
                    let name = layer.map_or_else(|| format!("Layer {}", usize::from(layer_id) + 1), |l| l.name.clone());
                    let locked = layer.is_some_and(|l| l.locked);
                    let hidden_mask = active.viewer.hidden_layers;
                    let active_hidden = (hidden_mask & (1u8 << layer_id)) != 0;
                    (layer_id, name, locked, active_hidden, hidden_mask)
                }) {
                    ui.separator();
                    let status_suffix = if locked {
                        " · locked"
                    } else if active_hidden {
                        " · hidden"
                    } else {
                        ""
                    };
                    let badge_text = if locked {
                        format!("{layer_name} (Locked)")
                    } else if active_hidden {
                        format!("{layer_name} (Hidden)")
                    } else {
                        layer_name.clone()
                    };
                    let badge_color = if locked {
                        tokens.warning
                    } else if active_hidden {
                        tokens.text_dim
                    } else {
                        tokens.text
                    };
                    let badge_resp = ui
                        .scope(|ui| {
                            ui.set_max_width(header.badge_max_w);
                            ui.add(egui::Button::new(egui::RichText::new(badge_text).color(badge_color).size(12.0)).truncate())
                        })
                        .inner
                        .on_hover_text(format!(
                            "Active layer: {layer_name}{status_suffix} (Layer {} of 8 — click to open Layers)",
                            usize::from(active_layer_id) + 1
                        ));
                    remember(ui, "world.activeLayerBadge", &badge_resp);
                    if badge_resp.clicked() {
                        app.ui.world.sidebar_collapsed = false;
                    }
                    if hidden_mask != 0 {
                        let hidden_count = hidden_mask.count_ones();
                        let hidden_resp = ui
                            .add_enabled(
                                visual_enabled,
                                egui::Button::new(egui::RichText::new(format!("{hidden_count} hidden")).color(tokens.warning).size(12.0))
                                    .fill(tokens.accent_soft),
                            )
                            .on_hover_text("Layers hidden on your screen only. Click to show all layers.");
                        remember(ui, "world.hiddenLayersBadge", &hidden_resp);
                        if hidden_resp.clicked() && !app.ui.world.unfinished() {
                            for layer_idx in 0..8u8 {
                                if (hidden_mask & (1u8 << layer_idx)) != 0 {
                                    run(app, "komaphone.world.setLayerHidden", json!({"layer": layer_idx, "hidden": false}));
                                }
                            }
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if right > 0.0 {
                        ui.add_space(right + 6.0);
                    }
                    crate::komaphone_account::pill(app, ui);
                    crate::komaphone_studio::mode_toggle(app, ui);
                    let drag_w = (ui.available_width() - 6.0).max(0.0);
                    let (rect, response) = ui.allocate_exact_size(egui::vec2(drag_w, 32.0), Sense::click_and_drag());
                    ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), rect));
                    if response.drag_started() && app.custom_titlebar {
                        crate::titlebar::start_os_move(ui.ctx());
                    }
                    if response.double_clicked() && app.custom_titlebar {
                        let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                    }
                });
            });
            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
    toolbar(app, ui);
    egui::Panel::bottom("world-status").exact_size(50.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(8, 4))).show(ui, |ui| {
        let status_text = if app.ui.world.has_stranded_draft() {
            "Current stroke has not been saved".into()
        } else if app.ui.world.blender_active {
            "Blending · stroke in progress".into()
        } else if app.ui.world.draft.as_ref().is_some_and(|d| d.drawing) {
            "Drawing · stroke in progress".into()
        } else if app.ui.world.draft.as_ref().is_some_and(|d| d.submitted) {
            "Saving locally…".into()
        } else if app.session.worlds.error.is_none()
            && let Some(active) = app.session.worlds.active.as_ref()
            && active.viewer.review.as_ref().is_some_and(|r| r.interval.is_some())
            && !app.session.worlds.has_pending_edits()
        {
            if active.pending > 0 {
                let edits = if active.pending == 1 { "1 edit".to_owned() } else { format!("{} edits", active.pending) };
                format!("Saved locally · {edits} waiting to sync")
            } else {
                format!("Saved locally · Synced revision {}", active.info.revision)
            }
        } else {
            app.session.worlds.status()
        };
        ui.horizontal(|ui| {
            if let Some(active) = app.session.worlds.active.as_ref() {
                let scale = crate::komaphone_workspace::deep_canvas_scale_label(&active.viewer.camera);
                let zoom_resp = ui.add(egui::Label::new(egui::RichText::new(&scale).size(12.0)).selectable(false));
                remember(ui, "world.zoom", &zoom_resp);
                let dim_resp = ui
                    .add(egui::Label::new(egui::RichText::new(crate::komaphone_workspace::UNBOUNDED_CANVAS_LABEL).color(tokens.text_dim).size(12.0)).selectable(false))
                    .on_hover_text("Deep-zoom canvas without fixed pixel dimensions");
                remember(ui, "world.dimensions", &dim_resp);
                ui.separator();
            }
            ui.add(egui::Label::new(&status_text).selectable(false).truncate()).on_hover_text(&status_text);
        });
        let (banner_error, is_local_notice) = match (app.ui.world.message.as_ref(), app.session.worlds.error.as_ref()) {
            (Some(msg), _) if msg.as_str() != status_text.as_str() => (Some(msg), true),
            (_, Some(err)) if err.as_str() != status_text.as_str() => (Some(err), false),
            _ => (None, false),
        };
        if let Some(message) = banner_error {
            let color = if is_local_notice { tokens.warning } else { tokens.danger };
            ui.add(egui::Label::new(egui::RichText::new(message).color(color)).selectable(false).truncate()).on_hover_text(message);
        } else if let Some(notice) = app.session.worlds.active.as_ref().and_then(|a| a.notice.as_ref()).or(app.session.worlds.notice.as_ref()) {
            ui.add(egui::Label::new(notice).selectable(false).truncate()).on_hover_text(notice);
        } else {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Wheel: zoom · Middle drag or Space: pan · Right-click: quick wheel · Alt+Right-drag: size · Shared paper · Eraser erases everyone's ink; Undo mine only undoes yours",
                    )
                    .color(tokens.text_dim),
                )
                .selectable(false)
                .truncate(),
            );
        }
    });
    panels::sidebar(app, ui);
    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
        if !app.session.worlds.connected() {
            disconnected_card(app, ui, tokens);
        } else if app.session.worlds.active.is_some() {
            drawing_area(app, ui);
        } else {
            ui.centered_and_justified(|ui| {
                ui.add(egui::Label::new("Create a named canvas, open one from your list, or accept an invitation.").selectable(false));
            });
        }
    });
    invite_preview_modal(app, ui.ctx());
}

fn disconnected_card(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: Tokens) {
    let avail = ui.available_size();
    let card_w = (avail.x - 32.0).clamp(240.0, 420.0);
    let inner_w = (card_w - 48.0).max(160.0);
    let top_pad = ((avail.y - 216.0) * 0.42).max(20.0);
    let side_pad = ((avail.x - card_w) * 0.5).max(0.0);
    let primary_stroke = if tokens.bevel { tokens.field_border } else { tokens.primary_bg };
    let visual_enabled = !app.ui.world.has_stranded_draft();
    ui.add_space(top_pad);
    ui.horizontal(|ui| {
        ui.add_space(side_pad);
        ui.allocate_ui_with_layout(egui::vec2(card_w, ui.available_height().max(1.0)), egui::Layout::top_down(egui::Align::Min), |ui| {
            egui::Frame::NONE
                .fill(tokens.card)
                .stroke(egui::Stroke::new(1.0, tokens.card_border))
                .corner_radius(egui::CornerRadius::same(4))
                .inner_margin(egui::Margin::same(24))
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 10.0;
                    ui.add(
                        egui::Label::new(egui::RichText::new("Sign in to open Shared Canvases").size(17.0).strong().color(tokens.text))
                            .wrap()
                            .selectable(false),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(
                                "Sign in with Google to create or collaborate on shared deep-zoom canvases. Your Local Infinite Canvases remain available offline anytime.",
                            )
                            .color(tokens.text_dim),
                        )
                        .wrap()
                        .selectable(false),
                    );
                    ui.add_space(4.0);
                    let sign_in_resp = ui.add(
                        egui::Button::new(egui::RichText::new("Sign in with Google").color(tokens.primary_text).strong())
                            .fill(tokens.primary_bg)
                            .stroke(egui::Stroke::new(1.0, primary_stroke))
                            .corner_radius(egui::CornerRadius::same(4))
                            .min_size(egui::vec2(inner_w, 32.0)),
                    );
                    remember(ui, "world.disconnected.signIn", &sign_in_resp);
                    if sign_in_resp.clicked() {
                        crate::komaphone_account::open_sign_in_gate(
                            app,
                            Some(crate::komaphone_account::PostSignInTarget::SharedCanvases),
                            None,
                        );
                    }
                    let local_resp = ui.add_enabled(
                        visual_enabled,
                        egui::Button::new(egui::RichText::new("Open Local Infinite Canvases (offline)").color(tokens.text))
                            .fill(tokens.field)
                            .stroke(egui::Stroke::new(1.0, tokens.field_border))
                            .corner_radius(egui::CornerRadius::same(4))
                            .min_size(egui::vec2(inner_w, 30.0)),
                    );
                    remember(ui, "world.disconnected.localCanvases", &local_resp);
                    if local_resp.clicked() && !app.ui.world.unfinished() {
                        app.ui.world.open = false;
                        crate::komaphone_canvas::open(app);
                    }
                });
        });
    });
}

fn invite_preview_modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let Some(preview) = app.session.worlds.invite_preview.clone() else {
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
        } else if !app.session.worlds.busy()
            && (app.session.worlds.error.is_some() || app.session.worlds.worker_stopped())
            && let Some(draft) = app.ui.world.draft.as_mut()
        {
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
        crate::Tool::Eyedropper => WorldTool::Eyedropper,
        crate::Tool::Hand => WorldTool::Pan,
        _ => WorldTool::Brush,
    };
    select_world_tool_kind(app, kind);
}

pub(crate) fn select_world_tool_kind(app: &mut PhotocraftApp, tool: WorldTool) {
    app.ui.world.brush_resize = None;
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
            crate::tool_memory::select(app, crate::Tool::PaintBucket);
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

fn percent_control(ui: &mut egui::Ui, value: &mut f32, name: &str) -> bool {
    let mut percentage = (*value * 100.0).round();
    let response = ui.add(egui::DragValue::new(&mut percentage).range(0.0..=100.0).speed(1.0).suffix("%"));
    remember(ui, name, &response);
    let changed = response.changed();
    if changed {
        *value = (percentage / 100.0).clamp(0.0, 1.0);
    }
    changed
}

fn percent_slider_control(ui: &mut egui::Ui, value: &mut f32, label: &str, name: &str, enabled: bool) -> bool {
    let lbl = ui.add(egui::Label::new(label).selectable(false));
    let mut percentage = (*value * 100.0).round();
    let slider_resp = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = 52.0;
            ui.add_enabled(enabled, egui::Slider::new(&mut percentage, 0.0..=100.0).show_value(false)).labelled_by(lbl.id)
        })
        .inner;
    let drag_resp =
        ui.add_enabled(enabled, egui::DragValue::new(&mut percentage).range(0.0..=100.0).speed(1.0).max_decimals(0).suffix("%")).labelled_by(lbl.id);
    let changed = slider_resp.changed() || drag_resp.changed();
    let resp = slider_resp.union(drag_resp);
    remember(ui, name, &resp);
    if changed {
        *value = (percentage / 100.0).clamp(0.0, 1.0);
    }
    changed
}

pub(crate) const TOOLBAR_HEIGHT: f32 = 62.0;

const BLENDER_TUNE_POPUP_ID: &str = "world-blender-tune-popup";

const BLENDER_TUNE_CONTROL_IDS: [&str; 5] =
    ["world.blender.strength", "world.blender.blurStrength", "world.blender.radius", "world.blender.colorRate", "world.blender.allLayers"];

fn blender_short_label(preset_name: &str) -> &str {
    match preset_name {
        "Blender Blur" => "Blur",
        "Blender Basic" => "Basic",
        "Blender Knife Edge" => "Knife",
        "Blender Textured Soft" => "Soft",
        "Blender Rake" => "Rake",
        _ => preset_name,
    }
}

fn forget_blender_preset_controls(ctx: &egui::Context) {
    crate::komaphone_workspace::forget_rects(ctx, BLENDER_PRESET_BUTTONS.iter().map(|(_, id, _)| *id));
}

fn forget_blender_tune_controls(ctx: &egui::Context) {
    crate::komaphone_workspace::forget_rects(ctx, BLENDER_TUNE_CONTROL_IDS);
}

fn enforce_world_mode_tool(app: &mut PhotocraftApp, ctx: &egui::Context) -> bool {
    let studio_mode = app.ui.komaphone.studio_mode;
    if !studio_mode {
        if app.ui.world.tool == WorldTool::Blender && !app.ui.world.unfinished() {
            select_world_tool_kind(app, WorldTool::Brush);
        }
        crate::komaphone_workspace::forget_rect(ctx, "world.tool.blender");
        if app.ui.world.tool != WorldTool::Blender {
            forget_blender_preset_controls(ctx);
        }
    }
    studio_mode
}

fn blender_tune_popover(ui: &mut egui::Ui, smudge: &mut photocraft_paint::SmudgeSettings, visual_editing: bool, tokens: Tokens) -> bool {
    let popup_id = egui::Id::unique(BLENDER_TUNE_POPUP_ID);
    let tune_resp = ui
        .add_enabled(visual_editing, egui::Button::new("Tune").selected(egui::Popup::is_id_open(ui.ctx(), popup_id)))
        .on_hover_text("Adjust Blender strength, blur, radius, color rate, and all-layers sampling");
    remember(ui, "world.blender.tune", &tune_resp);
    let mut changed = false;
    let mut shown = false;
    if visual_editing {
        egui::Popup::from_toggle_button_response(&tune_resp).id(popup_id).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            shown = true;
            ui.set_min_width(210.0);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);
            let mode_name = match smudge.mode {
                photocraft_paint::SmudgeMode::Blur => "Blur",
                photocraft_paint::SmudgeMode::Dulling => "Dulling",
                photocraft_paint::SmudgeMode::Smearing => "Smearing",
            };
            ui.add(egui::Label::new(egui::RichText::new(format!("Mode: {mode_name}")).color(tokens.text_dim).size(12.0)).selectable(false));
            ui.horizontal(|ui| {
                changed |= percent_slider_control(ui, &mut smudge.smudge_length, "Strength", "world.blender.strength", visual_editing);
            });
            ui.horizontal(|ui| {
                let mut blur_strength = smudge.effective_blur_strength();
                if percent_slider_control(ui, &mut blur_strength, "Blur", "world.blender.blurStrength", visual_editing) {
                    smudge.blur_strength = Some(blur_strength);
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                changed |= percent_slider_control(ui, &mut smudge.smudge_radius, "Radius", "world.blender.radius", visual_editing);
            });
            ui.horizontal(|ui| {
                changed |= percent_slider_control(ui, &mut smudge.color_rate, "Color", "world.blender.colorRate", visual_editing);
            });
            let all_resp = ui
                .add_enabled(visual_editing, egui::Checkbox::new(&mut smudge.sample_all_layers, "All layers"))
                .on_hover_text("Sample colors from all visible layers when blending");
            remember(ui, "world.blender.allLayers", &all_resp);
            changed |= all_resp.changed();
        });
    } else {
        egui::Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_blender_tune_controls(ui.ctx());
    }
    changed
}

fn blender_toolbar_options(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, visual_editing: bool, tokens: Tokens) {
    let before = app.session.tools.brush.clone();
    let mut brush = before.clone();
    let mut smudge = brush.smudge.unwrap_or_default();
    let size_label = ui.add(egui::Label::new("Size").selectable(false));
    let mut slider_size = brush.size.clamp(1.0, 500.0);
    let slider_resp = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = 128.0;
            ui.add_enabled(visual_editing, egui::Slider::new(&mut slider_size, 1.0..=500.0).logarithmic(true).show_value(false)).labelled_by(size_label.id)
        })
        .inner;
    if slider_resp.changed() {
        brush.size = slider_size;
    }
    let value_resp = ui
        .add_enabled(
            visual_editing,
            egui::DragValue::new(&mut brush.size).range(1.0..=photocraft_paint::MAX_BRUSH_SIZE).speed(0.5).max_decimals(1).suffix(" px"),
        )
        .labelled_by(size_label.id);
    let size_changed = slider_resp.changed() || value_resp.changed();
    remember(ui, "world.width", &slider_resp.union(value_resp));
    ui.separator();

    let current_preset = app.session.tools.current_preset.as_deref();
    let mut picked_preset: Option<&str> = None;
    for (preset_name, control_id, tooltip) in BLENDER_PRESET_BUTTONS {
        let selected = current_preset.is_some_and(|c| c.eq_ignore_ascii_case(preset_name));
        let resp = ui.add_enabled(visual_editing, egui::Button::new(blender_short_label(preset_name)).selected(selected)).on_hover_text(tooltip);
        remember(ui, control_id, &resp);
        if resp.clicked() && idle {
            picked_preset = Some(preset_name);
        }
    }

    let smudge_changed = blender_tune_popover(ui, &mut smudge, visual_editing, tokens);
    brush_presets_and_settings_buttons(app, ui, idle, visual_editing);
    if let Some(preset_name) = picked_preset {
        app.ui.world.message = None;
        let _ = app.run("tools.setBrush", json!({"preset": preset_name}));
        refresh_locked_width_from_brush(app);
    } else if idle {
        if smudge_changed || brush.smudge.is_none() {
            brush.smudge = Some(smudge);
        }
        if before != brush {
            app.ui.world.message = None;
        }
        crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
    }
    lock_width_checkbox(app, ui, idle, visual_editing, size_changed);
}

pub(crate) const BLENDER_PRESET_BUTTONS: [(&str, &str, &str); 5] = [
    ("Blender Blur", "world.blender.preset.blur", "Blur mode — soft round tip that softens edges without pulling color"),
    ("Blender Basic", "world.blender.preset.basic", "Dulling mode — medium-soft round tip that mixes and softens neighboring colors"),
    ("Blender Knife Edge", "world.blender.preset.knifeEdge", "Smearing mode — crisp directional flat blade that pulls sharp paint ridges"),
    ("Blender Textured Soft", "world.blender.preset.texturedSoft", "Smearing mode — chalky paper-textured tip for soft organic blending"),
    ("Blender Rake", "world.blender.preset.rake", "Smearing mode — 5-bristle directional rake that streaks paint across strokes"),
];

pub(super) fn toolbar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    sync_world_tool(app);
    let studio_mode = enforce_world_mode_tool(app, ui.ctx());
    let tokens = Tokens::get(ui.ctx());
    let wtool = app.ui.world.tool;
    let bar_height = TOOLBAR_HEIGHT;
    egui::Panel::top("world-tools").exact_size(bar_height).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(8, 4))).show(
        ui,
        |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
            ui.spacing_mut().button_padding.x = 6.0;
            let idle = !app.ui.world.unfinished();
            let visual_idle = !app.ui.world.has_stranded_draft();
            let visual_editing = visual_idle && !reviewing(app);

            // Row 1: Primary tools, color controls, and undo/redo/home.
            egui::ScrollArea::horizontal()
                .id_salt("world-tools-row1")
                .max_height(26.0)
                .auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(24.0);
                        ui.spacing_mut().interact_size.x = 34.0;
                        for (label, target, id, tip) in [
                            ("Brush", WorldTool::Brush, "world.tool.brush", "Brush (B)"),
                            ("Pencil", WorldTool::Pencil, "world.tool.pencil", "Pencil"),
                            ("Eraser", WorldTool::Eraser, "world.tool.eraser", "Eraser (E)"),
                            ("Blender", WorldTool::Blender, "world.tool.blender", "Color Smudge / Blender (M)"),
                            ("Fill", WorldTool::Fill, "world.tool.fill", "Paint Bucket Fill (G)"),
                            ("Pick color", WorldTool::Eyedropper, "world.tool.eyedropper", "Eyedropper / Pick color (I, or Alt+click)"),
                            ("Pan", WorldTool::Pan, "world.tool.pan", "Pan canvas (or hold Space)"),
                        ] {
                            if target == WorldTool::Blender && !studio_mode {
                                continue;
                            }
                            let selected = wtool == target;
                            let can_use = visual_idle && (target == WorldTool::Pan || visual_editing);
                            let response = ui.add_enabled(can_use, egui::Button::new(label).selected(selected)).on_hover_text(tip);
                            remember(ui, id, &response);
                            if response.clicked() && idle {
                                select_world_tool_kind(app, target);
                            }
                        }
                        ui.separator();
                        let [fg_r, fg_g, fg_b, _] = app.session.tools.foreground;
                        let mut fg = [fg_r, fg_g, fg_b].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
                        let fg_title = crate::color_picker_ui::title_for(tl!("Foreground Color"));
                        let fg_resp = crate::widgets::color_edit_button_srgb(ui, &mut fg, &fg_title).on_hover_text("Foreground color");
                        remember(ui, "world.color", &fg_resp);
                        if fg_resp.changed() {
                            app.ui.world.message = None;
                            let _ = app.run(
                                "tools.setColors",
                                json!({"foreground": [f32::from(fg[0]) / 255.0, f32::from(fg[1]) / 255.0, f32::from(fg[2]) / 255.0, 1.0]}),
                            );
                        }
                        let swap_resp = ui.button("Swap").on_hover_text("Swap foreground and background colors (X)");
                        remember(ui, "world.color.swap", &swap_resp);
                        if swap_resp.clicked() {
                            app.ui.world.message = None;
                            let _ = app.run("tools.swapColors", json!({}));
                        }
                        let [bg_r, bg_g, bg_b, _] = app.session.tools.background;
                        let mut bg = [bg_r, bg_g, bg_b].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
                        let bg_title = crate::color_picker_ui::title_for(tl!("Background Color"));
                        let bg_resp = crate::widgets::color_edit_button_srgb(ui, &mut bg, &bg_title).on_hover_text("Background color");
                        remember(ui, "world.color.bg", &bg_resp);
                        if bg_resp.changed() {
                            app.ui.world.message = None;
                            let _ = app.run(
                                "tools.setColors",
                                json!({"background": [f32::from(bg[0]) / 255.0, f32::from(bg[1]) / 255.0, f32::from(bg[2]) / 255.0, 1.0]}),
                            );
                        }
                        let colors_resp = ui.button("Colors").on_hover_text("Color picker and palette");
                        remember(ui, "world.colors.panel", &colors_resp);
                        egui::Popup::from_toggle_button_response(&colors_resp).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                            ui.set_min_width(240.0);
                            ui.set_max_width(260.0);
                            ui.data_mut(|data| data.insert_temp::<f32>(crate::panels::color_field_fill_id(), 160.0_f32));
                            crate::panels::color_field(app, ui);
                            ui.separator();
                            ui.collapsing("Palette", |ui| crate::panels::swatches_ui::panel(app, ui));
                        });
                        ui.separator();
                        button(app, ui, "Undo mine", "komaphone.world.undo", json!({}), visual_editing);
                        button(app, ui, "Redo mine", "komaphone.world.redo", json!({}), visual_editing);
                        button(app, ui, "Home", "komaphone.world.home", json!({}), visual_idle);
                        if app.ui.world.has_stranded_draft() && ui.button("Retry unfinished stroke").clicked() {
                            input::finish(app);
                        }
                    });
                });

            // Row 2: Active tool options (single fixed height across all tools, including Blender).
            let wtool = app.ui.world.tool;
            egui::ScrollArea::horizontal()
                .id_salt("world-tools-row2")
                .max_height(26.0)
                .auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_min_height(24.0);
                        ui.spacing_mut().interact_size.x = 34.0;
                        match wtool {
                            WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser => {
                                let before = app.session.tools.brush.clone();
                                let mut brush = before.clone();
                                let active_tool = active_world_tool(app);
                                let size_label = ui.add(egui::Label::new("Size").selectable(false));
                                let mut slider_size = brush.size.clamp(1.0, 500.0);
                                let slider_resp = ui
                                    .scope(|ui| {
                                        ui.spacing_mut().slider_width = 128.0;
                                        ui.add_enabled(visual_editing, egui::Slider::new(&mut slider_size, 1.0..=500.0).logarithmic(true).show_value(false))
                                            .labelled_by(size_label.id)
                                    })
                                    .inner;
                                if slider_resp.changed() {
                                    brush.size = slider_size;
                                }
                                let value_resp = ui
                                    .add_enabled(
                                        visual_editing,
                                        egui::DragValue::new(&mut brush.size)
                                            .range(1.0..=photocraft_paint::MAX_BRUSH_SIZE)
                                            .speed(0.5)
                                            .max_decimals(1)
                                            .suffix(" px"),
                                    )
                                    .labelled_by(size_label.id);
                                let size_changed = slider_resp.changed() || value_resp.changed();
                                let size_resp = slider_resp.union(value_resp);
                                remember(ui, "world.width", &size_resp);
                                ui.add(egui::Label::new("Opacity").selectable(false));
                                ui.add_enabled_ui(visual_editing, |ui| {
                                    percent_control(ui, &mut brush.opacity, "world.opacity");
                                });
                                let slot_h = ui.spacing().interact_size.y;
                                ui.allocate_ui_with_layout(egui::vec2(76.0, slot_h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    ui.set_min_size(egui::vec2(76.0, slot_h));
                                    if active_tool != crate::Tool::Pencil {
                                        ui.add(egui::Label::new("Flow").selectable(false));
                                        ui.add_enabled_ui(visual_editing, |ui| {
                                            percent_control(ui, &mut brush.flow, "world.flow");
                                        });
                                    }
                                });
                                let show_hard = active_tool != crate::Tool::Pencil && matches!(brush.tip, photocraft_paint::TipShape::Round);
                                ui.allocate_ui_with_layout(egui::vec2(76.0, slot_h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    ui.set_min_size(egui::vec2(76.0, slot_h));
                                    if show_hard {
                                        ui.add(egui::Label::new("Hard").selectable(false)).on_hover_text("Brush hardness");
                                        ui.add_enabled_ui(visual_editing, |ui| {
                                            percent_control(ui, &mut brush.hardness, "world.hardness");
                                        });
                                    }
                                });
                                ui.add(egui::Label::new("Smooth").selectable(false)).on_hover_text("Stroke smoothing");
                                let mut smoothing = if brush.smoothing.enabled { brush.smoothing.amount } else { 0.0 };
                                ui.add_enabled_ui(visual_editing, |ui| {
                                    if percent_control(ui, &mut smoothing, "world.smoothing") {
                                        brush.smoothing.enabled = smoothing > 0.0;
                                        brush.smoothing.amount = smoothing;
                                    }
                                });
                                brush_presets_and_settings_buttons(app, ui, idle, visual_editing);
                                if idle {
                                    if before != brush {
                                        app.ui.world.message = None;
                                    }
                                    crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
                                }
                                lock_width_checkbox(app, ui, idle, visual_editing, size_changed);
                            }
                            WorldTool::Blender => blender_toolbar_options(app, ui, idle, visual_editing, tokens),
                            WorldTool::Fill => {
                                let tol_lbl = ui.add(egui::Label::new("Tolerance").selectable(false));
                                let tol_slider = ui
                                    .scope(|ui| {
                                        ui.spacing_mut().slider_width = 80.0;
                                        ui.add_enabled(visual_editing, egui::Slider::new(&mut app.ui.world.fill_tolerance, 0..=255).show_value(false))
                                            .labelled_by(tol_lbl.id)
                                    })
                                    .inner;
                                let tol_val = ui
                                    .add_enabled(visual_editing, egui::DragValue::new(&mut app.ui.world.fill_tolerance).range(0..=255).speed(1.0))
                                    .labelled_by(tol_lbl.id);
                                remember(ui, "world.fill.tolerance", &tol_slider.union(tol_val));

                                let exp_lbl =
                                    ui.add(egui::Label::new("Expand").selectable(false)).on_hover_text("Expand fill under anti-aliased outlines (0–2 px)");
                                let exp_resp = ui
                                    .add_enabled(visual_editing, egui::DragValue::new(&mut app.ui.world.fill_expand).range(0..=2).speed(0.1).suffix(" px"))
                                    .labelled_by(exp_lbl.id);
                                remember(ui, "world.fill.expand", &exp_resp);

                                let aa_resp = ui
                                    .add_enabled(visual_editing, egui::Checkbox::new(&mut app.ui.world.fill_anti_alias, "Anti-alias"))
                                    .on_hover_text("Smooth fill edges");
                                remember(ui, "world.fill.antiAlias", &aa_resp);

                                let all_resp = ui
                                    .add_enabled(visual_editing, egui::Checkbox::new(&mut app.ui.world.fill_all_layers, "All layers"))
                                    .on_hover_text("Use visible lines from all layers as fill boundaries");
                                remember(ui, "world.fill.allLayers", &all_resp);
                            }
                            WorldTool::Eyedropper => {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(
                                            "Click canvas to sample foreground color · Hold Alt + click with Brush, Pencil, Blender, or Fill to quick-pick",
                                        )
                                        .color(tokens.text_dim),
                                    )
                                    .selectable(false),
                                );
                            }
                            WorldTool::Pan => {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new("Drag canvas to pan · Mouse wheel to zoom · Hold Space anytime to pan").color(tokens.text_dim),
                                    )
                                    .selectable(false),
                                );
                            }
                        }
                    });
                });

            if wtool != WorldTool::Blender {
                forget_blender_preset_controls(ui.ctx());
                crate::komaphone_workspace::forget_rect(ui.ctx(), "world.blender.tune");
                forget_blender_tune_controls(ui.ctx());
                egui::Popup::close_id(ui.ctx(), egui::Id::unique(BLENDER_TUNE_POPUP_ID));
            }
            app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
            app.ui.world.tools.color = app.session.tools.foreground;
        },
    );
}

fn brush_presets_and_settings_buttons(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, visual_editing: bool) {
    let active_preset = app.session.tools.current_preset.as_deref().filter(|s| !s.is_empty());
    let presets_label = match active_preset {
        Some(name) => format!("Preset: {name}"),
        None => "Presets".to_owned(),
    };
    let presets_hover = match active_preset {
        Some(name) => format!("Brush preset: {name} (click for full picker, or right-click canvas for quick wheel)"),
        None => "Brush presets (right-click canvas for quick wheel)".to_owned(),
    };
    let presets_resp = ui
        .scope(|ui| {
            ui.set_max_width(220.0);
            ui.add_enabled(visual_editing, egui::Button::new(presets_label).selected(app.ui.brush_picker.is_some()).truncate())
        })
        .inner
        .on_hover_text(presets_hover);
    remember(ui, "world.brush.presets", &presets_resp);
    if presets_resp.clicked() && idle {
        if app.ui.brush_picker.is_some() {
            crate::brush_picker::close(&mut app.ui);
        } else {
            crate::brush_picker::open(&mut app.ui, ui.ctx(), [presets_resp.rect.left(), presets_resp.rect.bottom()]);
        }
    }
    let settings_resp =
        ui.add_enabled(visual_editing, egui::Button::new("Settings").selected(app.ui.panels.brush_settings)).on_hover_text("Open Brush Settings (F5)");
    remember(ui, "world.brush.settings", &settings_resp);
    if settings_resp.clicked() && idle {
        app.ui.panels.brush_settings = !app.ui.panels.brush_settings;
    }
}

fn lock_width_checkbox(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, visual_editing: bool, size_changed: bool) {
    let mut lock_width = app.ui.world.tools.lock_width;
    let lock_resp = ui
        .add_enabled(visual_editing, egui::Checkbox::new(&mut lock_width, "Lock"))
        .on_hover_text("Keep this stroke thickness in canvas coordinates while zooming.");
    remember(ui, "world.lockWidth", &lock_resp);
    let brush_size_changed_externally = app.ui.world.last_locked_brush_size != Some(app.session.tools.brush.size);
    if idle && (lock_resp.changed() || size_changed || (lock_width && (app.ui.world.world_locked_width.is_none() || brush_size_changed_externally))) {
        app.ui.world.tools.lock_width = lock_width;
        refresh_locked_width_from_brush(app);
    }
}
fn paint_world_brush_resize_hud(app: &PhotocraftApp, ui: &egui::Ui, rect: Rect, resize: WorldBrushResize) {
    let center = egui::pos2(resize.anchor[0], resize.anchor[1]);
    if !center.x.is_finite() || !center.y.is_finite() {
        return;
    }
    let brush = &app.session.tools.brush;
    let diameter = if brush.size.is_finite() { brush.size.clamp(1.0, photocraft_paint::MAX_BRUSH_SIZE) } else { 1.0 };
    let hardness = if brush.hardness.is_finite() { brush.hardness.clamp(0.0, 1.0) } else { 1.0 };
    let opacity = if brush.opacity.is_finite() { brush.opacity.clamp(0.0, 1.0) } else { 1.0 };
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

    let (vert_label, vert_value) =
        if resize.vary_hardness { ("Hardness", (hardness * 100.0).round() as i64) } else { ("Opacity", (opacity * 100.0).round() as i64) };
    let text = format!("Diameter: {} px · {vert_label}: {vert_value}%", diameter.round() as i64);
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
fn drawing_area(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let (rect, response) = ui.allocate_exact_size(ui.available_size().max(egui::vec2(1.0, 1.0)), Sense::click_and_drag());
    app.last_canvas_rect = rect;
    remember(ui, "world.drawing", &response);
    let Some(camera) = app.session.worlds.active.as_ref().map(|a| a.viewer.camera.clone()) else { return };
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
    if let Some(resize) = app.ui.world.brush_resize {
        paint_world_brush_resize_hud(app, ui, rect, resize);
    } else if response.hovered() || app.ui.world.pan.is_some() || app.ui.world.draft.as_ref().is_some_and(|d| d.drawing) || app.ui.world.blender_active {
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let (space, alt_down) = ui.input(|i| (i.key_down(egui::Key::Space), i.modifiers.alt));
        let over_canvas_layer = hover_pos.is_some_and(|p| rect.contains(p) && ui.ctx().layer_id_at(p) == Some(response.layer_id));
        let over_pill = hover_pos
            .is_some_and(|p| over_canvas_layer && offscreen_peer_indicators(app, ui.ctx(), rect, &viewport).iter().any(|ind| ind.pill_rect.contains(p)));
        let quick_pick = alt_down
            && !app.ui.world.blender_active
            && app.ui.world.draft.is_none()
            && matches!(app.ui.world.tool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Blender | WorldTool::Fill);
        if over_pill {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        } else if app.ui.world.pan.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if app.ui.world.tools.pan || space {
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
}
pub fn shortcuts(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if ctx.egui_wants_keyboard_input() || app.ui.world.unfinished() || reviewing(app) {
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
        app.ui.world.message = None;
        let _ = app.run("tools.decreaseBrushHardness", json!({}));
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::OpenBracket)) {
        app.ui.world.message = None;
        let _ = app.run("tools.decreaseBrushSize", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::CloseBracket)) {
        app.ui.world.message = None;
        let _ = app.run("tools.increaseBrushHardness", json!({}));
    } else if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::CloseBracket)) {
        app.ui.world.message = None;
        let _ = app.run("tools.increaseBrushSize", json!({}));
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F5)) {
        app.ui.panels.brush_settings = !app.ui.panels.brush_settings;
    }
}
fn reviewing(app: &PhotocraftApp) -> bool {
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
                "world.return",
                "workspace.workroom",
                "world.local",
                "world.peerLabels",
                "account.pill",
                "world.disconnected.signIn",
                "world.disconnected.localCanvases",
                "world.sidebar.signIn",
                "world.sidebar.localCanvases",
            ] {
                let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing {id} in {kind:?}"));
                assert!(viewport.contains_rect(rect), "{id} clipped outside 1280x720 in {kind:?}: {rect:?}");
            }
            let sign_in = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.signIn").unwrap();
            let local_btn = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.localCanvases").unwrap();
            assert!(local_btn.top() > sign_in.bottom(), "disconnected card CTAs must stack vertically: {sign_in:?} vs {local_btn:?}");
            assert!((sign_in.left() - local_btn.left()).abs() < 1.0, "disconnected card CTAs should align cleanly: {sign_in:?} vs {local_btn:?}");
            assert!(sign_in.width() <= 420.0, "disconnected card width must stay within 420px cap: {sign_in:?}");
            let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
            let toggle = crate::komaphone_workspace::control_rect(&ctx, "komaphone.mode.toggle").unwrap();
            let labels = crate::komaphone_workspace::control_rect(&ctx, "world.peerLabels").unwrap();
            let (_, reserved_right) = crate::titlebar::reserved(&app, &ctx);
            assert!(viewport.contains_rect(toggle), "mode toggle clipped outside 1280x720 in {kind:?}: {toggle:?}");
            assert!(labels.right() <= toggle.left(), "left header controls must not collide with mode toggle: {labels:?} vs {toggle:?}");
            assert!(toggle.right() <= pill.left(), "mode toggle must sit cleanly left of account pill: {toggle:?} vs {pill:?}");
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
        let sidebar_sign_in = crate::komaphone_workspace::control_rect(&ctx, "world.sidebar.signIn").unwrap().center();
        click_at(&mut app, &ctx, sidebar_sign_in);
        assert!(app.ui.account.modal_open);
        assert_eq!(app.ui.account.post_sign_in, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases));

        let card_local = crate::komaphone_workspace::control_rect(&ctx, "world.disconnected.localCanvases").unwrap().center();
        click_at(&mut app, &ctx, card_local);
        assert!(!app.ui.world.open);
        assert!(app.ui.canvas.open);
        app.ui.canvas.open = false;
        app.ui.world.open = true;

        // Tightest header state: connected + active canvas + collapsed sidebar + locked layer + hidden layers + custom titlebar.
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"2".repeat(32)).unwrap();
        let mut world = scene::shared::WorldState::new(canvas, owner, "Very Long Collaborative Canvas Name".into()).unwrap();
        world.layers[0].name = "Detailed Foreground Lineart".into();
        world.layers[0].locked = true;
        let world = std::sync::Arc::new(world);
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
        let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
        let toggle = crate::komaphone_workspace::control_rect(&ctx, "komaphone.mode.toggle").unwrap();
        let hidden = crate::komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").unwrap();
        let (_, reserved_right) = crate::titlebar::reserved(&app, &ctx);
        assert!(hidden.right() <= toggle.left(), "tightest 1280px header must not collide with mode toggle: {hidden:?} vs {toggle:?}");
        assert!(toggle.right() <= pill.left(), "mode toggle must not collide with account pill: {toggle:?} vs {pill:?}");
        assert!(pill.right() <= viewport.right() - reserved_right, "account pill must stay clear of caption buttons: {pill:?}");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.invitePreview.join").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.invitePreview.cancel").is_some());
    }

    #[test]
    fn wave3_blender_row_stays_62pt_alt_right_drag_resizes_and_debug_redacts_accept_code() {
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

        // 1. Simple mode hides Blender, forgets its control rects, and switches Blender -> Brush when idle.
        app.ui.komaphone.studio_mode = false;
        select_world_tool_kind(&mut app, WorldTool::Blender);
        run_frame(&mut app, 0.05, vec![]);
        run_frame(&mut app, 0.10, vec![]);
        assert_eq!(app.ui.world.tool, WorldTool::Brush);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.tool.blender").is_none());
        let draw_brush = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();

        // 2. Studio mode shows Blender and keeps toolbar height constant at 62.0 pt (zero vertical jump).
        assert_eq!(TOOLBAR_HEIGHT, 62.0);
        app.ui.komaphone.studio_mode = true;
        select_world_tool_kind(&mut app, WorldTool::Blender);
        run_frame(&mut app, 0.18, vec![]);
        run_frame(&mut app, 0.20, vec![]);
        assert_eq!(app.ui.world.tool, WorldTool::Blender);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.tool.blender").is_some());
        let draw_blender = crate::komaphone_workspace::control_rect(&ctx, "world.drawing").unwrap();
        assert!((draw_brush.top() - draw_blender.top()).abs() < 0.01, "toolbar jumped: {draw_brush:?} vs {draw_blender:?}");
        for (_, id, _) in BLENDER_PRESET_BUTTONS {
            let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing inline preset {id}"));
            assert!(rect.bottom() <= draw_blender.top() + 0.5, "preset {id} overflowed below toolbar: {rect:?}");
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
        for id in BLENDER_TUNE_CONTROL_IDS {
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

        // 4. WorldUi Debug continues to redact accept_code (HIC-09).
        app.ui.world.accept_code = "SECRET-INVITE-9999".into();
        let dbg = format!("{:?}", app.ui.world);
        assert!(!dbg.contains("SECRET-INVITE-9999"), "WorldUi Debug leaked accept_code: {dbg}");
        assert!(dbg.contains("<redacted>"), "WorldUi Debug missing redacted marker: {dbg}");
    }
}
