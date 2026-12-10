//! Shared canvases: controls and pointer presentation only. All durable changes
//! use the same engine commands as automation.
use crate::{PhotocraftApp, theme::Tokens};
use egui::{Rect, Sense};
use photocraft_engine::scene::{self, Camera, CanvasId, StrokeId, Viewport, shared::TourStop};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod input;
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
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn prune(app: &mut PhotocraftApp, ctx: &egui::Context) {
    render::prune(app);
    thumbnails::prune(app, ctx);
    if app.ui.world.account != app.session.worlds.account {
        app.ui.world.cancel_gesture_for_switch();
        app.ui.world.account = app.session.worlds.account.clone();
        app.ui.world.selected = None;
        app.ui.world.name = WorldUi::default().name;
        app.ui.world.rename.clear();
        app.ui.world.bookmark = WorldUi::default().bookmark;
        app.ui.world.accept_code.clear();
        app.ui.world.invite_to = None;
        app.ui.world.tour_name = WorldUi::default().tour_name;
        app.ui.world.tour_stops.clear();
        app.ui.world.tour_edit = None;
        app.ui.world.export_path.clear();
        app.ui.world.export_tour = None;
        app.ui.world.source = None;
        app.ui.world.pending_create_canvas = None;
        app.ui.world.pending_deep_link = None;
        app.ui.world.pending_invite_endpoint = None;
        app.ui.world.last_world_error = None;
        if !app.ui.world.unfinished() {
            app.ui.world.message = None;
        }
        app.ui.world.highlights = Default::default();
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldUi {
    pub open: bool,
    pub sidebar_collapsed: bool,
    pub show_peer_labels: bool,
    pub tools: crate::komaphone_canvas::CanvasUi,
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
}
impl Default for WorldUi {
    fn default() -> Self {
        Self {
            open: false,
            sidebar_collapsed: false,
            show_peer_labels: true,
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
            next_view_checkpoint: 0.0,
            view_save_due: None,
            last_time: None,
            account: None,
            pending_create_canvas: None,
            pending_deep_link: None,
            pending_invite_endpoint: None,
            last_locked_brush_size: None,
            last_world_error: None,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
struct Draft {
    account: photocraft_engine::worlds::Account,
    id: StrokeId,
    stroke: crate::komaphone_canvas::DraftStroke,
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
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DrawingSnapshot {
    draft: Option<Box<Draft>>,
}
impl WorldUi {
    pub(crate) fn unfinished(&self) -> bool {
        self.draft.is_some()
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
            ui.horizontal_centered(|ui| {
                ui.add_space(left);
                ui.add(egui::Label::new(egui::RichText::new("Komaphone · Shared canvases").strong()).selectable(false));
                if app.ui.world.sidebar_collapsed
                    && let Some(active) = app.session.worlds.active.as_ref()
                {
                    ui.separator();
                    let active_name = active.info.name.as_str();
                    let name_resp = ui
                        .scope(|ui| {
                            ui.set_max_width(200.0);
                            ui.add(egui::Label::new(egui::RichText::new(active_name).strong().color(tokens.text)).selectable(false).truncate())
                        })
                        .inner
                        .on_hover_text(active_name);
                    remember(ui, "world.activeName", &name_resp);
                }
                let visual_enabled = !app.ui.world.has_stranded_draft();
                let response =
                    ui.add_enabled(visual_enabled, egui::Button::new("Workroom")).on_hover_text("Return to your drawing workroom with open drawings");
                remember(ui, "world.return", &response);
                remember(ui, "workspace.workroom", &response);
                if response.clicked() && !app.ui.world.unfinished() {
                    crate::komaphone_workspace::open_workroom(app);
                }
                let response = ui.add_enabled(visual_enabled, egui::Button::new("Local canvases"));
                remember(ui, "world.local", &response);
                if response.clicked() && !app.ui.world.unfinished() {
                    app.ui.world.open = false;
                    crate::komaphone_canvas::open(app);
                }
                ui.separator();
                let labels_resp = ui
                    .checkbox(&mut app.ui.world.show_peer_labels, "Collaborator names")
                    .on_hover_text("Show or hide name labels above collaborator cursors and live previews (local view only)");
                remember(ui, "world.peerLabels", &labels_resp);
                let (rect, response) = ui.allocate_exact_size(egui::vec2((ui.available_width() - right - 6.0).max(0.0), 32.0), Sense::click_and_drag());
                ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), rect));
                if response.drag_started() && app.custom_titlebar {
                    crate::titlebar::start_os_move(ui.ctx());
                }
            });
            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
    toolbar(app, ui);
    egui::Panel::bottom("world-status").exact_size(64.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(5)).show(ui, |ui| {
        let status_text = if app.ui.world.has_stranded_draft() {
            "Current stroke has not been saved".into()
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
        let banner_error = app
            .session
            .worlds
            .error
            .as_ref()
            .or(app.ui.world.message.as_ref())
            .filter(|msg| msg.as_str() != status_text.as_str());
        if let Some(message) = banner_error {
            ui.add(egui::Label::new(egui::RichText::new(message).color(tokens.danger)).selectable(false).truncate()).on_hover_text(message);
        } else if let Some(notice) = app.session.worlds.active.as_ref().and_then(|a| a.notice.as_ref()).or(app.session.worlds.notice.as_ref()) {
            ui.add(egui::Label::new(notice).selectable(false).truncate()).on_hover_text(notice);
        } else {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Wheel: zoom · Middle drag or Space: pan · Right-click: brush presets · Shared paper · Eraser erases everyone's ink; Undo mine only undoes yours",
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
            ui.centered_and_justified(|ui| {
                ui.add(egui::Label::new("Connect through Private room to share canvases. Your local canvases remain available offline.").selectable(false));
            });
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
    if let Some(draft) = &app.ui.world.draft
        && app.session.worlds.account.as_ref() == Some(&draft.account)
    {
        let canvas = draft.stroke.viewport.camera.canvas;
        if app.session.worlds.durable_strokes.contains(&(canvas, draft.id))
            || app
                .session
                .worlds
                .active
                .as_ref()
                .is_some_and(|a| a.info.canvas == canvas && a.display.canvas == canvas && a.display.strokes.contains_key(&draft.id))
        {
            app.ui.world.draft = None;
        } else if !app.session.worlds.busy()
            && (app.session.worlds.error.is_some() || app.session.worlds.worker_stopped())
            && let Some(draft) = app.ui.world.draft.as_mut()
        {
            draft.submitted = false;
        }
    }
    let selected = app.session.worlds.active.as_ref().map(|a| a.info.canvas);
    if app.ui.world.selected != selected {
        app.ui.world.selected = selected;
        app.ui.world.rename = app.session.worlds.active.as_ref().map_or_else(String::new, |a| a.info.name.clone());
        app.ui.world.pan = None;
        app.ui.world.view_save_due = None;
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
pub(super) fn active_world_tool(app: &PhotocraftApp) -> crate::Tool {
    if app.ui.world.tools.erase {
        crate::Tool::Eraser
    } else if app.ui.tool == crate::Tool::Pencil {
        crate::Tool::Pencil
    } else {
        crate::Tool::Brush
    }
}

pub(super) fn sync_world_tool(app: &mut PhotocraftApp) {
    if !app.ui.world.tools.pan {
        let wanted = match app.ui.tool {
            crate::Tool::Brush | crate::Tool::Pencil | crate::Tool::Eraser => app.ui.tool,
            _ if app.ui.world.tools.erase => crate::Tool::Eraser,
            _ => crate::Tool::Brush,
        };
        if app.ui.tool != wanted {
            crate::tool_memory::select(app, wanted);
        }
        crate::paint_mouse::sync_tool_brush(app);
        app.ui.world.tools.erase = app.ui.tool == crate::Tool::Eraser;
    }
    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
    app.ui.world.tools.color = app.session.tools.foreground;
}

fn select_world_tool(app: &mut PhotocraftApp, tool: crate::Tool) {
    app.ui.world.tools.pan = false;
    app.ui.world.tools.erase = tool == crate::Tool::Eraser;
    app.ui.world.message = None;
    crate::tool_memory::select(app, tool);
    crate::paint_mouse::sync_tool_brush(app);
    sync_world_tool(app);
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

fn toolbar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    sync_world_tool(app);
    let tokens = Tokens::get(ui.ctx());
    egui::Panel::top("world-tools").exact_size(42.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(6)).show(ui, |ui| {
        egui::ScrollArea::horizontal().id_salt("world-tools-scroll").auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.spacing_mut().button_padding.x = 5.0;
                ui.spacing_mut().interact_size.x = 34.0;
                let idle = !app.ui.world.unfinished();
                let visual_idle = !app.ui.world.has_stranded_draft();
                let visual_editing = visual_idle && !reviewing(app);
                let tool = active_world_tool(app);
                for (label, target, id) in [
                    ("Brush", Some(crate::Tool::Brush), "world.tool.brush"),
                    ("Pencil", Some(crate::Tool::Pencil), "world.tool.pencil"),
                    ("Eraser", Some(crate::Tool::Eraser), "world.tool.eraser"),
                    ("Pan", None, "world.tool.pan"),
                ] {
                    let selected = match target {
                        Some(t) => !app.ui.world.tools.pan && tool == t,
                        None => app.ui.world.tools.pan,
                    };
                    let response = ui.add_enabled(visual_idle && (target.is_none() || visual_editing), egui::Button::new(label).selected(selected));
                    remember(ui, id, &response);
                    if response.clicked() && idle {
                        match target {
                            Some(t) => select_world_tool(app, t),
                            None => {
                                app.ui.world.tools.pan = true;
                                app.ui.world.message = None;
                            }
                        }
                    }
                }
                ui.separator();
                let before = app.session.tools.brush.clone();
                let mut brush = before.clone();
                let active_tool = active_world_tool(app);
                let size_label = ui.add(egui::Label::new("Size").selectable(false));
                let slider_resp = ui
                    .scope(|ui| {
                        ui.spacing_mut().slider_width = 72.0;
                        ui.add_enabled(
                            visual_editing,
                            egui::Slider::new(&mut brush.size, 1.0..=photocraft_paint::MAX_BRUSH_SIZE).logarithmic(true).show_value(false),
                        )
                        .labelled_by(size_label.id)
                    })
                    .inner;
                let value_resp = ui
                    .add_enabled(
                        visual_editing,
                        egui::DragValue::new(&mut brush.size).range(1.0..=photocraft_paint::MAX_BRUSH_SIZE).speed(0.5).max_decimals(1).suffix(" px"),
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
                let active_preset = app.session.tools.current_preset.as_deref().filter(|s| !s.is_empty());
                let presets_label = match active_preset {
                    Some(name) => format!("Preset: {name}"),
                    None => "Presets".to_owned(),
                };
                let presets_hover = match active_preset {
                    Some(name) => format!("Brush preset: {name} (click to choose, or right-click canvas)"),
                    None => "Brush presets (or right-click canvas)".to_owned(),
                };
                let presets_resp = ui
                    .scope(|ui| {
                        ui.set_max_width(140.0);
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
                let settings_resp = ui
                    .add_enabled(visual_editing, egui::Button::new("Settings").selected(app.ui.panels.brush_settings))
                    .on_hover_text("Open Brush Settings (F5)");
                remember(ui, "world.brush.settings", &settings_resp);
                if settings_resp.clicked() && idle {
                    app.ui.panels.brush_settings = !app.ui.panels.brush_settings;
                }
                if idle {
                    if before != brush {
                        app.ui.world.message = None;
                    }
                    crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
                }
                ui.separator();
                let [fg_r, fg_g, fg_b, _] = app.session.tools.foreground;
                let mut fg = [fg_r, fg_g, fg_b].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8);
                let fg_title = crate::color_picker_ui::title_for(tl!("Foreground Color"));
                let fg_resp = crate::widgets::color_edit_button_srgb(ui, &mut fg, &fg_title).on_hover_text("Foreground color");
                remember(ui, "world.color", &fg_resp);
                if fg_resp.changed() {
                    app.ui.world.message = None;
                    let _ =
                        app.run("tools.setColors", json!({"foreground": [f32::from(fg[0]) / 255.0, f32::from(fg[1]) / 255.0, f32::from(fg[2]) / 255.0, 1.0]}));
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
                    let _ =
                        app.run("tools.setColors", json!({"background": [f32::from(bg[0]) / 255.0, f32::from(bg[1]) / 255.0, f32::from(bg[2]) / 255.0, 1.0]}));
                }
                let colors_resp = ui.button("Colors").on_hover_text("Color picker and palette");
                remember(ui, "world.colors.panel", &colors_resp);
                egui::Popup::from_toggle_button_response(&colors_resp).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                    ui.set_min_width(240.0);
                    ui.set_max_width(260.0);
                    ui.data_mut(|data| data.insert_temp(crate::panels::color_field_fill_id(), 160.0));
                    crate::panels::color_field(app, ui);
                    ui.separator();
                    ui.collapsing("Palette", |ui| crate::panels::swatches_ui::panel(app, ui));
                });
                let mut lock_width = app.ui.world.tools.lock_width;
                let lock_resp = ui
                    .add_enabled(visual_editing, egui::Checkbox::new(&mut lock_width, "Lock"))
                    .on_hover_text("Keep this stroke thickness in canvas coordinates while zooming.");
                remember(ui, "world.lockWidth", &lock_resp);
                let brush_size_changed_externally = app.ui.world.last_locked_brush_size != Some(app.session.tools.brush.size);
                if idle && (lock_resp.changed() || size_changed || (lock_width && (app.ui.world.world_locked_width.is_none() || brush_size_changed_externally)))
                {
                    app.ui.world.tools.lock_width = lock_width;
                    refresh_locked_width_from_brush(app);
                }
                ui.separator();
                button(app, ui, "Undo mine", "komaphone.world.undo", json!({}), visual_editing);
                button(app, ui, "Redo mine", "komaphone.world.redo", json!({}), visual_editing);
                button(app, ui, "Home", "komaphone.world.home", json!({}), visual_idle);
                if app.ui.world.has_stranded_draft() && ui.button("Retry unfinished stroke").clicked() {
                    input::finish(app);
                }
                app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(photocraft_paint::MAX_BRUSH_SIZE));
                app.ui.world.tools.color = app.session.tools.foreground;
            });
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
    if response.hovered() || app.ui.world.pan.is_some() || app.ui.world.draft.as_ref().is_some_and(|d| d.drawing) {
        let hover_pos = ui.input(|i| i.pointer.hover_pos());
        let space = ui.input(|i| i.key_down(egui::Key::Space));
        let over_canvas_layer = hover_pos.is_some_and(|p| rect.contains(p) && ui.ctx().layer_id_at(p) == Some(response.layer_id));
        let over_pill = hover_pos
            .is_some_and(|p| over_canvas_layer && offscreen_peer_indicators(app, ui.ctx(), rect, &viewport).iter().any(|ind| ind.pill_rect.contains(p)));
        if over_pill {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        } else if app.ui.world.pan.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if app.ui.world.tools.pan || space {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        } else if reviewing(app) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Default);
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
                let axes = crate::brush_cursor::pen_axes(&xf, brush, app.stylus.sample());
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
        select_world_tool(app, crate::Tool::Brush);
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::E)) {
        select_world_tool(app, crate::Tool::Eraser);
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
