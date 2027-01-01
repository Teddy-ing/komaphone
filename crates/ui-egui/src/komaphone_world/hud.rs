//! Shared Canvas `Option B` spatial chrome: `44 px` top header, `44 px` left SVG icon rail,
//! floating matte HUD pills, contextual playback transport, and disconnected/empty cards.
//!
//! Styled in Krita 5's matte neutral desktop grammar via [`Tokens`]: flat neutral surfaces,
//! crisp `1 px` borders, `3-4 px` corners, restrained blue accent, and calm emerald strictly
//! via [`semantic_emerald`] for Synced/Ready states. All mutations cross the existing engine
//! command seam.

use egui::{
    Align, Align2, Area, Color32, Context, CornerRadius, CursorIcon, FontId, Frame, Id, Key, Layout, Margin, Order, Popup, PopupCloseBehavior, Pos2, Rect,
    RectAlign, Response, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2, ViewportCommand, pos2, vec2,
};
use photocraft_engine::canvases::Flight;
use photocraft_engine::scene::shared::{
    LayerBlendMode, WorldLayer,
    review::{self, Interval},
    tours::TourPlayback,
};
use photocraft_paint::{MAX_BRUSH_SIZE, TipShape};
use serde_json::{Value, json};

use crate::komaphone_account::{PostSignInTarget, open_sign_in_gate, semantic_emerald};
use crate::komaphone_workspace::{UNBOUNDED_CANVAS_LABEL, deep_canvas_scale_label, forget_rect, forget_rects, home_back_button, open_home, remember};
use crate::theme::{self, Tokens};
use crate::{PhotocraftApp, Tool, icons, widgets};

use super::{
    CanvasId, WorldDockTab, WorldLineCap, WorldLineOptions, WorldLineStyle, WorldShapeJoin, WorldShapeKind, WorldShapeMode, WorldShapeOptions, WorldTool,
    active_world_tool, can_retry_unfinished, fly_to_peer_camera, is_right_dock_visible, line, panels, retry_unfinished, reviewing, run, scene,
    select_world_tool_kind, set_right_dock_visible, shape, sync_line_lock_width, sync_lock_width, sync_shape_lock_width, sync_world_tool,
};

pub(super) const HEADER_HEIGHT: f32 = 44.0;
pub(super) const LEFT_RAIL_WIDTH: f32 = 44.0;

const CONTROL_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const CONTROL_HEIGHT: f32 = 24.0;
const SLIDER_MAX_BRUSH_SIZE: f32 = 500.0;
const DEFAULT_BRUSH_SIZE: f32 = 20.0;

const SYNC_POPUP_ID: &str = "world-sync-popover";
const PEERS_POPUP_ID: &str = "world-peers-popover";
const LINE_STYLE_POPUP_ID: &str = "world-line-style-popup";
const LINE_ARROWS_POPUP_ID: &str = "world-line-arrows-popup";
const SHAPE_STYLE_POPUP_ID: &str = "world-shape-style-popup";
const HUD_LAYERS_POPUP_ID: &str = "world-hud-layers-popover";
const HUD_BOOKMARKS_POPUP_ID: &str = "world-hud-bookmarks-popover";
const HUD_REVIEW_SPEED_POPUP_ID: &str = "world-hud-review-speed-popover";
const TOAST_DISMISSED_ID: &str = "world-toast-dismissed";
const TRANSPORT_WIDTH_ID: &str = "world-transport-width";

const BRUSH_VALUE_IDS: [&str; 4] = ["world.width", "world.opacity", "world.brush.lockWidth", "world.lockWidth"];
const STUDIO_BRUSH_ONLY_IDS: [&str; 6] =
    ["world.brush.preset", "world.brush.presets", "world.brush.mode", "world.brush.settings", "world.flow", "world.hardness"];
const FILL_OPTION_IDS: [&str; 4] = ["world.fill.tolerance", "world.fill.expand", "world.fill.antiAlias", "world.fill.allLayers"];
const LINE_BUTTON_IDS: [&str; 2] = ["world.line.style", "world.line.arrows"];
const LINE_STYLE_POPUP_IDS: [&str; 6] =
    ["world.line.style.solid", "world.line.style.dashed", "world.line.style.dotted", "world.line.cap.round", "world.line.cap.flat", "world.line.cap.square"];
const LINE_ARROW_POPUP_IDS: [&str; 5] =
    ["world.line.arrowStart", "world.line.arrowEnd", "world.line.arrowWidth", "world.line.arrowLength", "world.line.arrowConcavity"];
const SHAPE_OPTION_IDS: [&str; 4] = ["world.shape.mode.outline", "world.shape.mode.fill", "world.shape.style", "world.shape.radius"];
const SHAPE_STYLE_POPUP_IDS: [&str; 6] = [
    "world.shape.style.solid",
    "world.shape.style.dashed",
    "world.shape.style.dotted",
    "world.shape.join.miter",
    "world.shape.join.round",
    "world.shape.join.bevel",
];
const TRANSPORT_IDS: [&str; 6] =
    ["world.transport.pill", "world.transport.playPause", "world.transport.exit", "world.transport.scrub", "world.transport.speed", "world.transport.markSeen"];
const ALL_TOOL_IDS: [&str; 10] = [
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

/// Matte deterministic avatar colors chosen for >= 4.5:1 contrast with white initials on all themes.
const PEER_AVATAR_PALETTE: [Color32; 6] = [
    Color32::from_rgb(0x2E, 0x5B, 0x88),
    Color32::from_rgb(0x23, 0x6B, 0x6E),
    Color32::from_rgb(0x7A, 0x52, 0x26),
    Color32::from_rgb(0x66, 0x42, 0x78),
    Color32::from_rgb(0x35, 0x6B, 0x45),
    Color32::from_rgb(0x85, 0x44, 0x3C),
];

#[derive(Clone, Copy)]
struct ButtonState {
    selected: bool,
    enabled: bool,
}

#[derive(Clone, Copy)]
struct SliderSpec {
    label: &'static str,
    min: f32,
    max: f32,
    curve: Option<f32>,
    reset: Option<f32>,
    wheel_step: Option<f32>,
    enabled: bool,
}

#[derive(Clone, Copy)]
struct PillAnchor {
    id: &'static str,
    pivot: Align2,
    pos: Pos2,
    bounds: Rect,
    margin: Margin,
}

#[derive(Clone)]
struct SyncInfo {
    pill_label: String,
    dot_color: Color32,
    full_status: String,
    pending: usize,
    has_conflict: bool,
    active_canvas: Option<CanvasId>,
}

#[derive(Clone)]
struct PeerEntry {
    profile: scene::OwnerId,
    name: String,
    initial: String,
    color: Color32,
}

#[derive(Clone)]
enum ActiveTransport {
    Review(Interval),
    Tour { name: String, playback: TourPlayback, duration_ms: u64 },
    Flight(Flight),
}

struct HudSnapshot {
    active_layer: u8,
    hidden_mask: u8,
    layers: Vec<WorldLayer>,
    layer_order: Vec<u8>,
    bookmarks: Vec<scene::Bookmark>,
    scale_label: String,
    transport: Option<ActiveTransport>,
}

#[derive(Clone, Copy)]
struct DropdownSpec<'a> {
    label: &'a str,
    icon: Option<&'a str>,
    max_width: f32,
    active: bool,
    enabled: bool,
    text_color: Color32,
}

#[derive(Clone, Copy)]
struct TopBarLeft<'a> {
    is_local: bool,
    active_name: Option<&'a str>,
    active_revision: Option<u64>,
    sync: &'a SyncInfo,
    unseen: u64,
    name_max_w: f32,
}

// ------------------------------------------------------------------ 1. Top Spatial Header

/// Single slim `44 px` custom-titlebar-integrated header for Local & Shared Canvases.
pub(super) fn top_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    let is_local = app.session.worlds.is_local();
    let ready = app.session.worlds.ready();
    let sync = compute_sync_info(app, &tokens);
    let active_name = if ready { app.session.worlds.active.as_ref().map(|a| a.info.name.clone()) } else { None };
    let active_revision = if ready { app.session.worlds.active.as_ref().map(|a| a.canonical.revision) } else { None };
    let unseen = if is_local { 0 } else { unseen_change_count(app) };
    let peers = if !is_local && ready { collect_remote_peers(app) } else { Vec::new() };
    let margin = Margin::symmetric(8, 0);

    egui::Panel::top("world-heading")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), HEADER_HEIGHT))
        .frame(Frame::NONE.fill(tokens.chrome).inner_margin(margin))
        .show(ui, |ui| {
            let full = ui.max_rect();
            crate::zoom_field::set_title_bar_rect(ui.ctx(), full);
            paint_bottom_panel_edge(ui, margin, tokens.separator);

            let compact = full.width() < 1400.0;
            let spacing = if compact { 4.0 } else { 6.0 };
            let name_max_w = if full.width() < 980.0 {
                104.0
            } else if compact {
                164.0
            } else {
                220.0
            };

            let left_end = ui
                .horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    ui.spacing_mut().button_padding = vec2(if compact { 5.0 } else { 6.0 }, 3.0);
                    if caption_left > 0.0 {
                        ui.add_space(caption_left);
                    }
                    top_bar_left(
                        app,
                        ui,
                        TopBarLeft { is_local, active_name: active_name.as_deref(), active_revision, sync: &sync, unseen, name_max_w },
                        &tokens,
                    );
                    ui.cursor().left()
                })
                .inner;

            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 6.0 } else { full.right() };
            let right_rect = Rect::from_min_max(pos2(left_end.min(right_edge), full.top()), pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
            right_ui.spacing_mut().item_spacing.x = spacing;
            top_bar_right(app, &mut right_ui, &peers, compact, is_local, !is_local && ready && active_name.is_some(), &tokens);
            let right_start = right_ui.cursor().right();

            top_bar_drag_spacer(app, ui, full, left_end, right_start);

            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
}

fn top_bar_left(app: &mut PhotocraftApp, ui: &mut Ui, info: TopBarLeft<'_>, tokens: &Tokens) {
    let TopBarLeft { is_local, active_name, active_revision, sync, unseen, name_max_w } = info;
    let visual_enabled = !app.ui.world.has_stranded_draft() && ui.is_enabled();
    let home_resp = home_back_button(ui, visual_enabled).on_hover_text("Return to Komaphone Home without closing open drawings");
    remember(ui, "world.home", &home_resp);
    if home_resp.clicked() && !app.ui.world.unfinished() {
        open_home(app);
    }

    let default_menu_label = if is_local { "Local Canvases" } else { "Shared Canvases" };
    let (active_folder_name, disambiguate_folder) = if active_name.is_some() { resolve_active_canvas_folder(app) } else { (None, None) };
    let menu_label = active_name.unwrap_or(default_menu_label);
    let menu_spec = DropdownSpec {
        label: menu_label,
        icon: None,
        max_width: name_max_w,
        active: app.ui.world.canvas_gallery_open,
        enabled: visual_enabled,
        text_color: tokens.text,
    };
    let (menu_resp, a11y_label) = match (active_name, disambiguate_folder.as_deref()) {
        (Some(name), Some(folder_prefix)) => {
            let clean_name = name.trim();
            let resp = paint_prefixed_dropdown_pill(ui, folder_prefix, clean_name, menu_spec, tokens);
            (resp, format!("{folder_prefix} / {clean_name}"))
        }
        _ => (paint_dropdown_pill(ui, menu_spec, tokens), menu_label.to_owned()),
    };
    let menu_tip = if let Some(name) = active_name {
        if let Some(fname) = active_folder_name {
            format!("{name} (in {fname}) - open Canvas Gallery to switch, create, or manage canvases")
        } else {
            format!("{name} - open Canvas Gallery to switch, create, or manage canvases")
        }
    } else if is_local {
        "Open Canvas Gallery to switch, create, or manage Local and Shared Canvases".to_owned()
    } else {
        "Open Canvas Gallery or sign in to choose a Shared Canvas".to_owned()
    };
    menu_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_enabled, &a11y_label));
    let menu_resp = attach_tooltip(menu_resp, &menu_tip, visual_enabled);
    remember(ui, "world.canvasMenu", &menu_resp);
    if active_name.is_some() {
        remember(ui, "world.activeName", &menu_resp);
    } else {
        forget_rect(ui.ctx(), "world.activeName");
    }
    if visual_enabled && menu_resp.clicked() && !app.ui.world.unfinished() {
        if app.session.worlds.ready() || is_local || app.session.worlds.local_available() {
            app.ui.world.canvas_gallery_open = true;
        } else {
            open_sign_in_gate(app, Some(PostSignInTarget::SharedCanvases), None);
        }
    }

    if is_local {
        local_mode_status_chip(app, ui, tokens);
    } else {
        forget_rect(ui.ctx(), "world.localStatus");
        sync_pill_with_popover(app, ui, sync, tokens);
    }

    if !is_local && unseen > 0 {
        let label = if unseen > 999 { "999+ new".to_owned() } else { format!("{unseen} new") };
        let resp = paint_accent_badge(ui, &label, visual_enabled, tokens);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_enabled, &label));
        let tip = format!("{unseen} unseen change{} since your last review - click to review", if unseen == 1 { "" } else { "s" });
        let resp = attach_tooltip(resp, &tip, visual_enabled);
        remember(ui, "world.unseenBadge", &resp);
        if visual_enabled && resp.clicked() && !app.ui.world.unfinished() {
            app.ui.world.active_drawer = WorldDockTab::World;
            set_right_dock_visible(app, true);
            if app.session.is_enabled("komaphone.world.review.begin") {
                run(app, "komaphone.world.review.begin", json!({}));
            }
        }
    } else {
        forget_rect(ui.ctx(), "world.unseenBadge");
    }

    if let Some(rev) = active_revision {
        let label = format!("Rev {rev}");
        let rev_color = tokens.accessible_meta_on(tokens.chrome);
        let resp = ui
            .add(egui::Label::new(RichText::new(&label).font(theme::mono(11.0)).color(rev_color)).sense(Sense::hover()).selectable(false))
            .on_hover_text(format!("Current canvas revision ({rev})"));
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &label));
        remember(ui, "world.revision", &resp);
    } else {
        forget_rect(ui.ctx(), "world.revision");
    }
}

fn local_mode_status_chip(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    // Cleanly suppress the Shared sync recovery popover in Local mode.
    Popup::close_id(ui.ctx(), Id::unique(SYNC_POPUP_ID));
    forget_rects(ui.ctx(), ["world.sync.retry", "world.sync.copyRetained", "world.notice.dismiss"]);

    let (label, dot_color, tip) = if app.ui.world.has_stranded_draft() {
        ("Local · Unfinished", tokens.warning, "An unfinished stroke has not been saved to PC yet — click to retry")
    } else if app.session.worlds.worker_stopped() {
        ("Local · Storage stopped", tokens.danger, "Local canvas storage stopped; restart Komaphone")
    } else if !app.session.worlds.ready() {
        ("Local · Unavailable", tokens.text_dim, "Local canvas storage is unavailable")
    } else if app.ui.world.is_drawing_draft() || app.ui.world.blender_active || app.ui.world.is_submitted_draft() || app.session.worlds.has_pending_edits() {
        ("Local · Saving on PC…", tokens.accent, "Saving changes locally on this PC")
    } else {
        ("Local · Saved on PC", semantic_emerald(tokens), "Saved locally on this PC — works offline anytime with unlimited storage")
    };

    let clickable_retry = app.ui.world.has_stranded_draft() && can_retry_unfinished(app);
    let resp = paint_static_status_chip(ui, label, dot_color, clickable_retry, tokens);
    resp.widget_info(|| egui::WidgetInfo::labeled(if clickable_retry { egui::Role::Button } else { egui::Role::Label }, true, label));
    let resp = if clickable_retry { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }.on_hover_text(tip);
    remember(ui, "world.localStatus", &resp);
    remember(ui, "world.syncPill", &resp);
    if clickable_retry && resp.clicked() {
        retry_unfinished(app);
    }
}

fn sync_pill_with_popover(app: &mut PhotocraftApp, ui: &mut Ui, sync: &SyncInfo, tokens: &Tokens) {
    let popup_id = Id::unique(SYNC_POPUP_ID);
    let is_open = Popup::is_id_open(ui.ctx(), popup_id);
    let resp = paint_status_chip(ui, &sync.pill_label, sync.dot_color, is_open, tokens);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &sync.pill_label));
    let resp = attach_tooltip(resp, &sync.full_status, true);
    remember(ui, "world.syncPill", &resp);

    let mut shown = false;
    Popup::from_toggle_button_response(&resp)
        .id(popup_id)
        .align(RectAlign::BOTTOM_START)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(10), tokens))
        .show(|ui| {
            shown = true;
            ui.set_min_width(240.0);
            ui.set_max_width(320.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            sync_popover_body(app, ui, sync, tokens);
        });
    if !shown {
        forget_rects(ui.ctx(), ["world.sync.retry", "world.sync.copyRetained", "world.notice.dismiss"]);
    }
}

fn sync_popover_body(app: &mut PhotocraftApp, ui: &mut Ui, sync: &SyncInfo, tokens: &Tokens) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot_rect, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
        ui.painter().circle_filled(dot_rect.center(), 3.5, sync.dot_color);
        ui.add(egui::Label::new(RichText::new("Sync & durability").strong().size(12.0).color(tokens.text)).selectable(false));
    });
    ui.add(egui::Label::new(RichText::new(&sync.full_status).size(11.5).color(tokens.text)).wrap().selectable(false));

    let msg = app.ui.world.message.clone();
    let err = app.session.worlds.error.clone();
    if let Some(ref m) = msg
        && m.as_str() != sync.full_status.as_str()
    {
        ui.add(egui::Label::new(RichText::new(m).size(11.5).color(tokens.warning)).wrap().selectable(false));
    }
    if let Some(ref e) = err
        && e.as_str() != sync.full_status.as_str()
        && msg.as_deref() != Some(e.as_str())
    {
        ui.add(egui::Label::new(RichText::new(e).size(11.5).color(tokens.danger)).wrap().selectable(false));
    }
    let active_notice = app.session.worlds.active.as_ref().and_then(|a| a.notice.clone());
    let world_notice = app.session.worlds.notice.clone();
    if let Some((notice, is_active)) = active_notice.map(|n| (n, true)).or_else(|| world_notice.map(|n| (n, false))) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let text_w = (ui.available_width() - 24.0).max(80.0);
            ui.allocate_ui(vec2(text_w, 0.0), |ui| {
                ui.set_width(text_w);
                ui.add(egui::Label::new(RichText::new(&notice).size(11.0).color(tokens.text_dim)).wrap().selectable(false));
            });
            let x_resp = paint_icon_button(ui, vec2(18.0, 18.0), "x", 11.0, ButtonState { selected: false, enabled: true }, tokens);
            let x_resp = attach_tooltip(x_resp, "Dismiss notice", true);
            remember(ui, "world.notice.dismiss", &x_resp);
            if x_resp.clicked() {
                if is_active && let Some(active) = app.session.worlds.active.as_mut() {
                    active.notice = None;
                } else {
                    super::clear_world_notice(app);
                }
            }
        });
    } else {
        forget_rect(ui.ctx(), "world.notice.dismiss");
    }

    sync_popover_actions(app, ui, sync);
    let version = format!("Komaphone v{}", env!("CARGO_PKG_VERSION"));
    ui.add(egui::Label::new(RichText::new(version).size(10.0).color(tokens.accessible_meta_on(tokens.card))).selectable(false));
}

fn sync_popover_actions(app: &mut PhotocraftApp, ui: &mut Ui, sync: &SyncInfo) {
    let stranded = app.ui.world.has_stranded_draft();
    let has_recovery = !app.session.worlds.recovery.is_empty();
    let has_pending = app.session.worlds.has_pending_edits() || sync.pending > 0;
    if stranded || has_recovery || has_pending {
        widgets::hairline(ui);
    }
    if stranded {
        let can_retry = can_retry_unfinished(app);
        let tip =
            if can_retry { "Save the retained unfinished stroke to this canvas" } else { "Return to the original account and canvas to retry this stroke" };
        let btn = ui.add_enabled(can_retry, egui::Button::new("Retry unfinished stroke")).on_hover_text(tip).on_disabled_hover_text(tip);
        remember(ui, "world.sync.retry", &btn);
        if btn.clicked() {
            retry_unfinished(app);
        }
    }
    if has_recovery || has_pending {
        let copy_tip =
            if has_recovery { "Copy retained conflicting or revoked edits as JSON" } else { "Use Load saved edits to inspect retained conflict edits" };
        let copy_btn = ui.add_enabled(has_recovery, egui::Button::new("Copy retained edits")).on_hover_text(copy_tip).on_disabled_hover_text(copy_tip);
        remember(ui, "world.sync.copyRetained", &copy_btn);
        if has_recovery
            && copy_btn.clicked()
            && let Ok(serialized) = serde_json::to_string(&app.session.worlds.recovery)
        {
            ui.ctx().copy_text(serialized);
            app.ui.world.message = Some("Copied retained edits to clipboard.".into());
        }
    }
    if (has_recovery || has_pending) && app.session.worlds.connected() {
        let idle = !stranded && app.session.is_enabled("komaphone.world.recovery");
        if ui.add_enabled(idle, egui::Button::new("Load saved edits")).clicked() && !app.ui.world.unfinished() {
            run(app, "komaphone.world.recovery", json!({}));
        }
    }
    if sync.has_conflict
        && let Some(canvas) = sync.active_canvas
    {
        let idle = !stranded && app.session.is_enabled("komaphone.world.recovery.resume");
        if ui.add_enabled(idle, egui::Button::new("Keep originals and continue")).clicked() && !app.ui.world.unfinished() {
            run(app, "komaphone.world.recovery.resume", json!({"canvas": canvas}));
        }
    }
    if (has_recovery || has_pending) && sync.active_canvas.is_some() && ui.button("Open World options").clicked() {
        app.ui.world.active_drawer = WorldDockTab::World;
        set_right_dock_visible(app, true);
        ui.close();
    }
}

fn top_bar_right(app: &mut PhotocraftApp, ui: &mut Ui, peers: &[PeerEntry], compact: bool, is_local: bool, can_share: bool, tokens: &Tokens) {
    crate::komaphone_account::pill(app, ui);

    if is_local {
        forget_rects(ui.ctx(), ["world.share", "world.peers", "world.peerLabels"]);
        Popup::close_id(ui.ctx(), Id::unique(PEERS_POPUP_ID));
        return;
    }

    let share_enabled = can_share && !app.ui.world.has_stranded_draft() && ui.is_enabled();
    let share_resp = paint_primary_pill(ui, "Share", share_enabled, tokens);
    share_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, share_enabled, "Share canvas"));
    let share_tip = if can_share { "Invite friends and manage canvas members" } else { "Open a shared canvas to invite members" };
    let share_resp = attach_tooltip(share_resp, share_tip, share_enabled);
    remember(ui, "world.share", &share_resp);
    if share_enabled && share_resp.clicked() {
        app.ui.world.share_modal_open = true;
    }

    if !peers.is_empty() {
        peer_avatars_with_popover(app, ui, peers, compact, tokens);
    } else {
        forget_rect(ui.ctx(), "world.peers");
        Popup::close_id(ui.ctx(), Id::unique(PEERS_POPUP_ID));
        if !app.ui.world.share_modal_open {
            forget_rect(ui.ctx(), "world.peerLabels");
        }
    }
}

fn peer_avatars_with_popover(app: &mut PhotocraftApp, ui: &mut Ui, peers: &[PeerEntry], compact: bool, tokens: &Tokens) {
    let max_shown = if compact { 3 } else { 4 };
    let shown = peers.len().min(max_shown);
    let overflow = peers.len().saturating_sub(shown);
    let dia = 22.0_f32;
    let step = 17.0_f32;
    let overflow_w = if overflow > 0 { 22.0 } else { 0.0 };
    let total_w = if shown > 0 { dia + step * (shown.saturating_sub(1) as f32) + overflow_w } else { overflow_w };
    let (rect, resp) = ui.allocate_exact_size(vec2(total_w, dia), Sense::click());

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let ring = if resp.hovered() { tokens.accent_border } else { tokens.chrome };
        for (idx, peer) in peers.iter().take(shown).enumerate() {
            let cx = rect.left() + dia * 0.5 + step * (idx as f32);
            let center = pos2(cx, rect.center().y);
            p.circle_filled(center, dia * 0.5, ring);
            p.circle_filled(center, dia * 0.5 - 1.2, peer.color);
            p.text(center, Align2::CENTER_CENTER, &peer.initial, theme::semibold(10.5), Color32::WHITE);
        }
        if overflow > 0 {
            let cx = rect.left() + dia * 0.5 + step * (shown as f32) + 2.0;
            let center = pos2(cx, rect.center().y);
            p.circle_filled(center, dia * 0.5, tokens.field);
            p.circle_stroke(center, dia * 0.5, Stroke::new(1.0, if resp.hovered() { tokens.accent_border } else { tokens.card_border }));
            p.text(center, Align2::CENTER_CENTER, format!("+{overflow}"), FontId::proportional(9.5), tokens.text);
        }
    }

    let tip = format!("{} active collaborator{} - click to locate or toggle names", peers.len(), if peers.len() == 1 { "" } else { "s" });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Active collaborators"));
    let resp = attach_tooltip(resp, &tip, true);
    remember(ui, "world.peers", &resp);

    let popup_id = Id::unique(PEERS_POPUP_ID);
    let mut shown_popup = false;
    Popup::from_toggle_button_response(&resp)
        .id(popup_id)
        .align(RectAlign::BOTTOM_END)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(8), tokens))
        .show(|ui| {
            shown_popup = true;
            ui.set_min_width(210.0);
            ui.set_max_width(260.0);
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.add(egui::Label::new(RichText::new("Active on this canvas").size(11.0).color(tokens.text_dim)).selectable(false));
            egui::ScrollArea::vertical().id_salt("world-peers-scroll").max_height(200.0).auto_shrink([false, true]).show_rows(
                ui,
                24.0,
                peers.len(),
                |ui, range| {
                    for idx in range {
                        if let Some(peer) = peers.get(idx) {
                            peer_popover_row(app, ui, peer, tokens);
                        }
                    }
                },
            );
            widgets::hairline(ui);
            let labels_resp = widgets::checkbox(ui, &mut app.ui.world.show_peer_labels, "Collaborator names")
                .on_hover_text("Show or hide name labels above collaborator cursors and live previews (local view only)");
            remember(ui, "world.peerLabels", &labels_resp);
        });
    if !shown_popup && !app.ui.world.share_modal_open {
        forget_rect(ui.ctx(), "world.peerLabels");
    }
}

fn peer_popover_row(app: &mut PhotocraftApp, ui: &mut Ui, peer: &PeerEntry, tokens: &Tokens) {
    let camera = panels::member_locate_camera(app, peer.profile);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
        ui.painter().circle_filled(dot.center(), 9.0, peer.color);
        ui.painter().text(dot.center(), Align2::CENTER_CENTER, &peer.initial, theme::semibold(9.5), Color32::WHITE);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(cam) = camera {
                let loc = paint_pill_button(ui, "Locate", false, true, tokens).on_hover_text("Fly to collaborator view");
                remember(ui, &format!("world.member.locate.{}", peer.profile.as_str()), &loc);
                if loc.clicked() {
                    fly_to_peer_camera(app, &cam);
                    ui.close();
                }
            }
            let max_w = ui.available_width().max(24.0);
            let galley = crate::tab_strip::elided(ui, &peer.name, FontId::proportional(11.5), tokens.text, max_w);
            let (tr, _) = ui.allocate_exact_size(vec2(max_w, 18.0), Sense::hover());
            ui.painter().galley(pos2(tr.left(), tr.center().y - galley.size().y * 0.5), galley, tokens.text);
        });
    });
}

fn top_bar_drag_spacer(app: &PhotocraftApp, ui: &mut Ui, full: Rect, left_end: f32, right_start: f32) {
    let l = left_end + 4.0;
    let r = right_start - 4.0;
    let gap = (r > l + 4.0).then(|| Rect::from_min_max(pos2(l, full.top()), pos2(r, full.bottom())));
    ui.ctx().data_mut(|data| data.insert_temp::<Rect>(crate::titlebar::modal_drag_area_id(), gap.unwrap_or(Rect::NOTHING)));
    if let Some(rect) = gap {
        let response = ui.interact(rect, Id::unique("komaphone-world-drag"), Sense::click_and_drag());
        if response.drag_started() && app.custom_titlebar {
            crate::titlebar::start_os_move(ui.ctx());
        }
        if response.double_clicked() && app.custom_titlebar {
            let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
            ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!maximized));
        }
    }
}

// ------------------------------------------------------------------ 2. Left SVG Icon Rail

/// Slim `44 px` docked left icon rail with the Shared Canvas tools, FG/BG/Swap, and Undo/Redo mine.
pub(super) fn left_tool_rail(app: &mut PhotocraftApp, ui: &mut Ui) {
    if !app.session.worlds.ready() || app.session.worlds.active.is_none() {
        forget_rects(ui.ctx(), ALL_TOOL_IDS.iter().copied());
        forget_rects(ui.ctx(), ["world.color", "world.color.bg", "world.color.swap", "komaphone.world.undo", "komaphone.world.redo"]);
        return;
    }
    sync_world_tool(app);
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(6, 8);
    let has_active = app.session.worlds.active.is_some();
    let idle = has_active && !app.ui.world.unfinished();
    let visual_idle = has_active && !app.ui.world.has_stranded_draft();
    let visual_editing = visual_idle && !reviewing(app);
    let wtool = app.ui.world.tool;

    egui::Panel::left("world-tool-rail").exact_size(LEFT_RAIL_WIDTH).resizable(false).frame(Frame::NONE.fill(tokens.chrome).inner_margin(margin)).show(
        ui,
        |ui| {
            paint_vertical_panel_edge(ui, margin, true, tokens.separator);
            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 3.0);
                for (target, icon_name, id, tip, label) in [
                    (WorldTool::Brush, "brush", "world.tool.brush", "Brush (B)", "Brush"),
                    (WorldTool::Pencil, "pencil", "world.tool.pencil", "Pencil", "Pencil"),
                    (WorldTool::Eraser, "eraser", "world.tool.eraser", "Eraser (E)", "Eraser"),
                    (WorldTool::Fill, "paint-bucket", "world.tool.fill", "Paint Bucket Fill (G)", "Fill"),
                    (
                        WorldTool::Line,
                        "slash",
                        "world.tool.line",
                        "Line (U / Shift+U) - drag for straight lines (Shift: 45\u{00b0} snap, Space: move, Esc: cancel)",
                        "Line",
                    ),
                    (
                        WorldTool::Rectangle,
                        "square",
                        "world.tool.rectangle",
                        "Square / Rectangle (Shift+U) - drag to draw (Shift: square, Alt: from center, Space: move, Esc: cancel)",
                        "Square / Rectangle",
                    ),
                    (
                        WorldTool::Triangle,
                        "triangle",
                        "world.tool.triangle",
                        "Triangle (Shift+U) - drag to draw (Shift: equilateral, Alt: from center, Space: move, Esc: cancel)",
                        "Triangle",
                    ),
                    (
                        WorldTool::Ellipse,
                        "circle",
                        "world.tool.ellipse",
                        "Ellipse / Circle (Shift+U) - drag to draw (Shift: circle, Alt: from center, Space: move, Esc: cancel)",
                        "Ellipse",
                    ),
                    (WorldTool::Eyedropper, "pipette", "world.tool.eyedropper", "Eyedropper / Pick color (I, or Alt+click)", "Pick color"),
                    (WorldTool::Pan, "hand", "world.tool.pan", "Pan canvas (or hold Space)", "Pan"),
                ] {
                    let selected = wtool == target;
                    let can_use = visual_idle && (target == WorldTool::Pan || visual_editing);
                    let resp = paint_icon_button(ui, vec2(32.0, 30.0), icon_name, 16.0, ButtonState { selected, enabled: can_use }, &tokens);
                    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, can_use, selected, label));
                    let resp = attach_tooltip(resp, tip, can_use);
                    remember(ui, id, &resp);
                    if can_use && resp.clicked() && idle {
                        select_world_tool_kind(app, target);
                    }
                }

                ui.add_space(4.0);
                widgets::hairline(ui);
                ui.add_space(5.0);
                rail_color_chips(app, ui, has_active, &tokens);

                ui.add_space(5.0);
                widgets::hairline(ui);
                ui.add_space(4.0);
                rail_history_button(app, ui, ("undo-2", "komaphone.world.undo", "Undo mine (Ctrl+Z) - only undoes your edits"), visual_editing, &tokens);
                rail_history_button(app, ui, ("redo-2", "komaphone.world.redo", "Redo mine (Ctrl+Y / Ctrl+Shift+Z)"), visual_editing, &tokens);
            });
        },
    );
}

fn rail_color_chips(app: &mut PhotocraftApp, ui: &mut Ui, enabled: bool, tokens: &Tokens) {
    let chip = 18.0_f32;
    let step = 10.0_f32;
    let group = chip + step;
    let (rect, _) = ui.allocate_exact_size(vec2(32.0, 44.0), Sense::hover());
    let left = (rect.center().x - group * 0.5).round();
    let swap_rect = Rect::from_min_size(pos2(left + group - 13.0, rect.top()), vec2(13.0, 13.0));
    let fg_rect = Rect::from_min_size(pos2(left, rect.top() + 16.0), vec2(chip, chip));
    let bg_rect = fg_rect.translate(vec2(step, step));

    // Interact background first so foreground wins clicks on the overlapping corner.
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let bg_resp = ui.interact(bg_rect, ui.scope_id().with("world-bg-chip"), sense);
    let fg_resp = ui.interact(fg_rect, ui.scope_id().with("world-fg-chip"), sense);
    let swap_resp = ui.interact(swap_rect, ui.scope_id().with("world-swap-chip"), sense);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let radius = CornerRadius::same(2);
        let paint_chip = |r: Rect, color: Color32| {
            let fill = if enabled { color } else { color.gamma_multiply(0.5) };
            p.rect_filled(r, radius, fill);
            p.rect_stroke(r, radius, Stroke::new(1.0, tokens.text.gamma_multiply(if enabled { 0.9 } else { 0.4 })), StrokeKind::Inside);
            p.rect_stroke(r, radius, Stroke::new(1.0, tokens.field_border), StrokeKind::Outside);
        };
        paint_chip(bg_rect, rgba_to_color32(app.session.tools.background));
        p.rect_filled(fg_rect.expand(1.5), CornerRadius::same(CHIP_RADIUS), tokens.chrome);
        paint_chip(fg_rect, rgba_to_color32(app.session.tools.foreground));
        if enabled && swap_resp.hovered() {
            p.rect_filled(swap_rect.expand(2.0), CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let swap_tint = if !enabled {
            tokens.text_faint
        } else if swap_resp.hovered() {
            tokens.text
        } else {
            tokens.icon
        };
        crate::swap_arrow::paint(p, swap_rect.min, swap_tint);
    }

    fg_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tl!("Foreground Color")));
    bg_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tl!("Background Color")));
    swap_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Swap foreground and background colors"));
    let fg_resp = attach_tooltip(fg_resp, "Foreground color", enabled);
    let bg_resp = attach_tooltip(bg_resp, "Background color", enabled);
    let swap_resp = attach_tooltip(swap_resp, "Swap foreground and background colors (X)", enabled);
    remember(ui, "world.color", &fg_resp);
    remember(ui, "world.color.bg", &bg_resp);
    remember(ui, "world.color.swap", &swap_resp);

    if enabled && fg_resp.clicked() {
        app.ui.world.message = None;
        app.ui.color_panel.background = false;
        let _ = crate::color_picker_ui::open(app, "foreground");
    } else if enabled && bg_resp.clicked() {
        app.ui.world.message = None;
        app.ui.color_panel.background = true;
        let _ = crate::color_picker_ui::open(app, "background");
    } else if enabled && swap_resp.clicked() {
        app.ui.world.message = None;
        let _ = app.run("tools.swapColors", json!({}));
        app.ui.world.tools.color = app.session.tools.foreground;
    }
}

fn rail_history_button(app: &mut PhotocraftApp, ui: &mut Ui, action: (&str, &str, &str), visual_editing: bool, tokens: &Tokens) {
    let (icon_name, cmd_id, tip) = action;
    let enabled = visual_editing && app.session.is_enabled(cmd_id);
    let resp = paint_icon_button(ui, vec2(32.0, 28.0), icon_name, 15.0, ButtonState { selected: false, enabled }, tokens);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tip));
    let resp = attach_tooltip(resp, tip, enabled);
    remember(ui, cmd_id, &resp);
    if enabled && resp.clicked() && !app.ui.world.unfinished() {
        run(app, cmd_id, json!({}));
    }
}

// ------------------------------------------------------------------ 3. Floating HUD Overlays

/// Floating matte `Order::Middle` HUD pills over the active Shared Canvas area.
pub(super) fn floating_overlays(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect) {
    if !canvas_rect.is_positive() {
        return;
    }
    let Some(snapshot) = snapshot_active_hud(app) else {
        floating_toast_only(app, ctx, canvas_rect);
        return;
    };

    studio_brush_pill(app, ctx, canvas_rect);

    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(MAX_BRUSH_SIZE));
    app.ui.world.tools.color = app.session.tools.foreground;

    let spatial_rect = spatial_hud_pill(app, ctx, canvas_rect, &snapshot);

    let transport_rect = if let Some(ref transport) = snapshot.transport {
        Some(transport_pill(app, ctx, canvas_rect, transport, spatial_rect))
    } else {
        forget_rects(ctx, TRANSPORT_IDS.iter().copied());
        forget_review_speed_popover(ctx, true);
        ctx.data_mut(|d| d.remove::<f32>(Id::unique(TRANSPORT_WIDTH_ID)));
        None
    };

    if !is_right_dock_visible(app) {
        reopen_dock_handle(app, ctx, canvas_rect);
    }

    let floor_y = [transport_rect, Some(spatial_rect)].into_iter().flatten().map(|r| r.top() - 8.0).fold(canvas_rect.bottom() - 10.0, f32::min);
    transient_toast(app, ctx, canvas_rect, floor_y);
}

/// Renders only the transient message/error toast when no canvas drawing area is active.
pub(super) fn floating_toast_only(app: &mut PhotocraftApp, ctx: &Context, bounds: Rect) {
    if bounds.is_positive() {
        transient_toast(app, ctx, bounds, bounds.bottom() - 14.0);
    }
}

const SMOOTHING_POPUP_ID: &str = "world-brush-smoothing-popup";
const SMOOTHING_BAR_IDS: [&str; 3] = ["world.brush.smoothing", "world.smoothing", "world.brush.smoothing.options"];
const SMOOTHING_POPUP_IDS: [&str; 5] = [
    "world.brush.smoothing.slider",
    "world.brush.smoothing.pulledString",
    "world.brush.smoothing.catchUp",
    "world.brush.smoothing.catchUpOnEnd",
    "world.brush.smoothing.adjustForZoom",
];

fn forget_smoothing_controls(ctx: &Context) {
    forget_rects(ctx, SMOOTHING_BAR_IDS.iter().copied());
    forget_rects(ctx, SMOOTHING_POPUP_IDS.iter().copied());
    Popup::close_id(ctx, Id::unique(SMOOTHING_POPUP_ID));
}

fn pill_vline(ui: &mut Ui, compact: bool, tokens: &Tokens) {
    let width = if compact { 5.0 } else { 9.0 };
    let (r, _) = ui.allocate_exact_size(vec2(width, 18.0), Sense::hover());
    if ui.is_rect_visible(r) {
        ui.painter().line_segment([r.center_top(), r.center_bottom()], Stroke::new(1.0, tokens.separator));
    }
}

fn studio_brush_pill(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect) {
    let wtool = if app.ui.world.tool == WorldTool::Blender { WorldTool::Brush } else { app.ui.world.tool };
    if matches!(wtool, WorldTool::Eyedropper | WorldTool::Pan) {
        forget_rects(ctx, BRUSH_VALUE_IDS.iter().chain(STUDIO_BRUSH_ONLY_IDS.iter()).chain(FILL_OPTION_IDS.iter()).copied());
        forget_smoothing_controls(ctx);
        forget_line_controls(ctx);
        forget_shape_controls(ctx);
        return;
    }
    let visual_editing = app.session.worlds.active.is_some() && !app.ui.world.has_stranded_draft() && !reviewing(app);
    let brush_idle = visual_editing && !app.ui.world.is_actively_drawing();
    let canvas_w = canvas_rect.width();
    let tight = canvas_w < 860.0;
    let medium = canvas_w < 1120.0;
    let is_brush_row = matches!(wtool, WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser | WorldTool::Blender);
    let compact_brush = is_brush_row && medium;
    let preset_w = if tight {
        72.0
    } else if medium {
        96.0
    } else {
        120.0
    };
    let slider_w = if is_brush_row {
        if tight {
            38.0
        } else if medium {
            46.0
        } else {
            76.0
        }
    } else if tight {
        48.0
    } else if canvas_w < 1040.0 {
        56.0
    } else {
        80.0
    };
    let anchor = PillAnchor {
        id: "world-studio-pill",
        pivot: Align2::CENTER_TOP,
        pos: pos2(canvas_rect.center().x, canvas_rect.top() + 8.0),
        bounds: canvas_rect,
        margin: if compact_brush { Margin::symmetric(6, 4) } else { Margin::symmetric(8, 4) },
    };
    floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
        ui.horizontal(|ui| {
            ui.set_height(CONTROL_HEIGHT);
            ui.spacing_mut().item_spacing.x = if compact_brush { 3.0 } else { 4.0 };
            match wtool {
                WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser | WorldTool::Blender => {
                    forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
                    forget_line_controls(ctx);
                    forget_shape_controls(ctx);
                    studio_standard_brush_row(app, ui, canvas_w, preset_w, slider_w, ButtonState { selected: brush_idle, enabled: visual_editing }, tokens);
                }
                WorldTool::Fill => {
                    forget_rects(ctx, BRUSH_VALUE_IDS.iter().chain(STUDIO_BRUSH_ONLY_IDS.iter()).copied());
                    forget_smoothing_controls(ctx);
                    forget_line_controls(ctx);
                    forget_shape_controls(ctx);
                    fill_options_row(app, ui, visual_editing, tokens);
                }
                WorldTool::Line => {
                    forget_rects(ctx, STUDIO_BRUSH_ONLY_IDS.iter().chain(FILL_OPTION_IDS.iter()).copied());
                    forget_smoothing_controls(ctx);
                    forget_shape_controls(ctx);
                    line_options_row(app, ui, slider_w, tight, ButtonState { selected: brush_idle, enabled: visual_editing }, tokens);
                }
                WorldTool::Rectangle | WorldTool::Triangle | WorldTool::Ellipse => {
                    forget_rects(ctx, STUDIO_BRUSH_ONLY_IDS.iter().chain(FILL_OPTION_IDS.iter()).copied());
                    forget_smoothing_controls(ctx);
                    forget_line_controls(ctx);
                    if let Some(kind) = wtool.shape_kind() {
                        shape_options_row(app, ui, kind, slider_w, tight, ButtonState { selected: brush_idle, enabled: visual_editing }, tokens);
                    }
                }
                WorldTool::Eyedropper | WorldTool::Pan => {}
            }
        });
    });
}

fn studio_standard_brush_row(app: &mut PhotocraftApp, ui: &mut Ui, canvas_w: f32, preset_w: f32, slider_w: f32, state: ButtonState, tokens: &Tokens) {
    let (idle, visual_editing) = (state.selected, state.enabled);
    let compact = canvas_w < 860.0;
    let medium = canvas_w < 1120.0;
    let size_field_w = if medium { 42.0 } else { 46.0 };
    let pct_field_w = if medium { 42.0 } else { 44.0 };
    let hard_slot_w = if medium { 72.0 } else { 76.0 };
    preset_dropdown_button(app, ui, preset_w, idle, visual_editing, tokens);
    pill_vline(ui, medium, tokens);

    let before = app.session.tools.brush.clone();
    let mut brush = before.clone();
    let active_tool = active_world_tool(app);
    if matches!(active_tool, Tool::Brush | Tool::Pencil) {
        let held = app.held_erase;
        let mode_w = if compact {
            70.0
        } else if medium {
            78.0
        } else {
            94.0
        };
        let clear = if active_tool == Tool::Pencil { &mut app.ui.tool_options.pencil_clear } else { &mut app.ui.tool_options.brush_clear };
        let mode_resp = ui
            .add_enabled_ui(visual_editing, |ui| {
                crate::panels::paint_mode_dropdown_width(ui, "world-brush-mode", &mut brush, clear, held, mode_w);
            })
            .response
            .on_hover_text("Brush blend mode");
        remember(ui, "world.brush.mode", &mode_resp);
        pill_vline(ui, medium, tokens);
    } else {
        forget_rect(ui.ctx(), "world.brush.mode");
    }
    let size_changed = size_control_sized(ui, "world-studio-size", slider_w, size_field_w, &mut brush.size, visual_editing, tokens);
    pill_vline(ui, medium, tokens);

    ui.add(egui::Label::new(RichText::new("Opac").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field_width(ui, &mut brush.opacity, "world.opacity", "Brush opacity", pct_field_w, visual_editing);
    pill_vline(ui, medium, tokens);

    ui.add(egui::Label::new(RichText::new("Flow").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field_width(ui, &mut brush.flow, "world.flow", "Brush flow", pct_field_w, visual_editing);

    let show_hard = active_tool != Tool::Pencil && matches!(brush.tip, TipShape::Round);
    let hard_enabled = show_hard && visual_editing;
    ui.allocate_ui_with_layout(vec2(hard_slot_w, CONTROL_HEIGHT), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(vec2(hard_slot_w, CONTROL_HEIGHT));
        ui.spacing_mut().item_spacing.x = if medium { 3.0 } else { 4.0 };
        let label_color = if show_hard { tokens.text_dim } else { tokens.text_faint };
        let lbl = ui.add(egui::Label::new(RichText::new("Hard").size(11.5).color(label_color)).selectable(false));
        let resp = percent_field_width(ui, &mut brush.hardness, "world.hardness", "Brush hardness", pct_field_w, hard_enabled);
        if !show_hard {
            let tip = if active_tool == Tool::Pencil { "Hardness does not apply to Pencil" } else { "Hardness applies to round tips only" };
            let _ = lbl.on_hover_text(tip);
            let _ = resp.on_disabled_hover_text(tip);
        }
    });
    pill_vline(ui, medium, tokens);

    brush_smoothing_control(ui, &mut brush, canvas_w, pct_field_w, visual_editing, tokens);
    pill_vline(ui, medium, tokens);

    let locked = app.ui.world.tools.lock_width;
    let toggled = paint_lock_width_toggle(ui, locked, compact, visual_editing, tokens);
    pill_vline(ui, medium, tokens);
    f5_settings_button(app, ui, canvas_w, idle, visual_editing, tokens);

    commit_world_brush(app, ui.ctx(), &before, &brush, idle);
    sync_lock_width(app, idle, if toggled { !locked } else { locked }, toggled, size_changed);
}

fn brush_smoothing_control(ui: &mut Ui, brush: &mut photocraft_paint::BrushSettings, canvas_w: f32, field_w: f32, visual_editing: bool, tokens: &Tokens) {
    let label_text = if canvas_w < 780.0 { "Smth" } else { "Smooth" };
    let label_color = if visual_editing { tokens.text_dim } else { tokens.text_faint };
    let lbl = ui.add(egui::Label::new(RichText::new(label_text).size(11.5).color(label_color)).selectable(false));
    let _ = lbl.on_hover_text("Brush smoothing (0-100%)");

    let mut amount = if brush.smoothing.enabled && brush.smoothing.amount.is_finite() { brush.smoothing.amount.clamp(0.0, 1.0) } else { 0.0 };
    let mut pct = amount * 100.0;
    let field_resp = ui
        .add_enabled_ui(visual_editing, |ui| widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", field_w, 22.0).accessible_name("Brush smoothing"))
        .inner
        .on_hover_text("Brush smoothing (0-100%)");
    let mut smooth_changed = field_resp.changed();
    if smooth_changed {
        amount = if pct.is_finite() { (pct / 100.0).clamp(0.0, 1.0) } else { 0.0 };
    }
    remember(ui, "world.brush.smoothing", &field_resp);
    remember(ui, "world.smoothing", &field_resp);

    let popup_id = Id::unique(SMOOTHING_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let pulled_active = brush.smoothing.pulled_string;
    let btn_resp = paint_smoothing_options_button(ui, open, pulled_active, visual_editing, tokens);
    let tip = if pulled_active { "Smoothing options (Pulled String Mode active)" } else { "Smoothing options (Pulled String Mode, Stroke Catch-Up, Zoom)" };
    btn_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, visual_editing, open || pulled_active, "Smoothing options"));
    let btn_resp = attach_tooltip(btn_resp, tip, visual_editing);
    remember(ui, "world.brush.smoothing.options", &btn_resp);

    let mut shown = false;
    if visual_editing {
        Popup::from_toggle_button_response(&btn_resp)
            .id(popup_id)
            .align(RectAlign::BOTTOM_START)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame(ui, Margin::same(10), tokens))
            .show(|ui| {
                shown = true;
                ui.set_width(214.0);
                ui.set_max_width(214.0);
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(RichText::new("Smoothing").strong().size(11.5).color(tokens.text)).selectable(false));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let readout = format!("{}%", (amount * 100.0).round() as i32);
                        ui.add(egui::Label::new(RichText::new(readout).font(theme::mono(11.0)).color(tokens.text_dim)).selectable(false));
                    });
                });
                let spec = SliderSpec { label: "Brush smoothing", min: 0.0, max: 1.0, curve: None, reset: Some(0.0), wheel_step: Some(0.05), enabled: true };
                let slider_resp = paint_horizontal_slider(ui, ui.scope_id().with("world-brush-smooth-slider"), 214.0, &mut amount, spec, tokens);
                if slider_resp.changed() {
                    smooth_changed = true;
                }
                remember(ui, "world.brush.smoothing.slider", &slider_resp);

                widgets::hairline(ui);

                let ps_resp = widgets::checkbox(ui, &mut brush.smoothing.pulled_string, "Pulled String Mode")
                    .on_hover_text("Lazy-mouse: paint only when the pointer pulls a string taut (length scales with Smoothing %)");
                remember(ui, "world.brush.smoothing.pulledString", &ps_resp);

                let cu_resp = widgets::checkbox(ui, &mut brush.smoothing.catch_up, "Stroke Catch-Up")
                    .on_hover_text("Keep pulling the brush toward a paused cursor during standard exponential smoothing");
                remember(ui, "world.brush.smoothing.catchUp", &cu_resp);

                let cue_resp = widgets::checkbox(ui, &mut brush.smoothing.catch_up_on_end, "Catch-Up on Stroke End")
                    .on_hover_text("Finish the stroke cleanly at the final pointer position on release");
                remember(ui, "world.brush.smoothing.catchUpOnEnd", &cue_resp);

                let zoom_resp = widgets::checkbox(ui, &mut brush.smoothing.adjust_for_zoom, "Adjust for Zoom")
                    .on_hover_text("Scale pulled-string length inversely with canvas zoom");
                remember(ui, "world.brush.smoothing.adjustForZoom", &zoom_resp);

                if brush.smoothing.pulled_string && amount <= 0.0 {
                    ui.add(
                        egui::Label::new(RichText::new("Raise Smoothing above 0% to pull string.").size(10.5).color(tokens.text_dim)).selectable(false).wrap(),
                    );
                }
            });
    } else {
        Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_rects(ui.ctx(), SMOOTHING_POPUP_IDS.iter().copied());
    }

    if smooth_changed {
        let clamped = if amount.is_finite() { amount.clamp(0.0, 1.0) } else { 0.0 };
        brush.smoothing.enabled = clamped > 0.0;
        brush.smoothing.amount = clamped;
    }
}

fn paint_smoothing_options_button(ui: &mut Ui, open: bool, pulled_active: bool, enabled: bool, tokens: &Tokens) -> Response {
    let enabled = enabled && ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(vec2(CONTROL_HEIGHT, CONTROL_HEIGHT), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let (fill, border, tint) = if !enabled {
            (tokens.field, tokens.card_border, tokens.text_faint)
        } else if open {
            (tokens.primary_bg, tokens.accent_border, tokens.primary_text)
        } else if pulled_active {
            (tokens.accent_soft, tokens.accent_border, tokens.accent_soft_text_pair(tokens.card).0)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, tokens.field_border, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, tokens.text)
        } else {
            (tokens.field, tokens.field_border, tokens.icon)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        if resp.has_focus() && enabled {
            ui.painter().rect_stroke(rect, CornerRadius::same(CONTROL_RADIUS), Stroke::new(1.0, tokens.accent), StrokeKind::Outside);
        }
        icons::paint(ui, rect, "settings", 13.0, tint);
    }
    resp
}

fn line_options_row(app: &mut PhotocraftApp, ui: &mut Ui, slider_w: f32, compact: bool, state: ButtonState, tokens: &Tokens) {
    let (idle, visual_editing) = (state.selected, state.enabled);
    let mut opts = app.ui.world.line;
    opts.sanitize();
    let before = opts;
    let size_changed = size_control_with(
        ui,
        "world-studio-line-size",
        slider_w,
        &mut opts.weight,
        ("Line size", "Line size value", line::DEFAULT_LINE_WEIGHT),
        visual_editing,
        tokens,
    );
    widgets::vline(ui, 18.0);
    ui.add(egui::Label::new(RichText::new("Opac").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field(ui, &mut opts.opacity, "world.opacity", "Line opacity", visual_editing);
    widgets::vline(ui, 18.0);

    line_style_popover(ui, &mut opts, visual_editing, tokens);
    line_arrows_popover(ui, &mut opts, visual_editing, tokens);

    widgets::vline(ui, 18.0);
    let locked = app.ui.world.tools.lock_width;
    let toggled = paint_lock_width_toggle(ui, locked, compact, visual_editing, tokens);
    if idle {
        opts.sanitize();
        if opts != before {
            app.ui.world.line = opts;
            app.ui.world.message = None;
        }
    }
    sync_line_lock_width(app, idle, if toggled { !locked } else { locked }, toggled, size_changed);
}

fn line_style_popover(ui: &mut Ui, opts: &mut WorldLineOptions, visual_editing: bool, tokens: &Tokens) {
    let popup_id = Id::unique(LINE_STYLE_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let r = paint_dropdown_pill(
        ui,
        DropdownSpec {
            label: opts.style.label(),
            icon: None,
            max_width: 78.0,
            active: open || opts.style != WorldLineStyle::Solid || opts.cap != WorldLineCap::Round,
            enabled: visual_editing,
            text_color: tokens.text,
        },
        tokens,
    );
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_editing, "Line style"));
    let resp = attach_tooltip(r, "Choose line pattern (Solid, Dashed, Dotted) and endpoint caps", visual_editing);
    remember(ui, "world.line.style", &resp);

    let mut shown = false;
    if visual_editing {
        Popup::from_toggle_button_response(&resp)
            .id(popup_id)
            .align(RectAlign::BOTTOM_START)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame(ui, Margin::same(10), tokens))
            .show(|ui| {
                shown = true;
                ui.set_width(188.0);
                ui.set_max_width(188.0);
                ui.spacing_mut().item_spacing = vec2(4.0, 6.0);
                ui.add(egui::Label::new(RichText::new("Pattern").size(11.0).color(tokens.text_dim)).selectable(false));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (style, id) in [
                        (WorldLineStyle::Solid, "world.line.style.solid"),
                        (WorldLineStyle::Dashed, "world.line.style.dashed"),
                        (WorldLineStyle::Dotted, "world.line.style.dotted"),
                    ] {
                        let selected = opts.style == style;
                        let b = paint_pill_button(ui, style.label(), selected, true, tokens);
                        b.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, style.label()));
                        remember(ui, id, &b);
                        if b.clicked() {
                            opts.style = style;
                        }
                    }
                });

                let caps_enabled = opts.style != WorldLineStyle::Dotted;
                ui.add(egui::Label::new(RichText::new("Caps").size(11.0).color(tokens.text_dim)).selectable(false));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (cap, label, id) in [
                        (WorldLineCap::Round, "Round", "world.line.cap.round"),
                        (WorldLineCap::Flat, "Flat", "world.line.cap.flat"),
                        (WorldLineCap::Square, "Square", "world.line.cap.square"),
                    ] {
                        let selected = if caps_enabled { opts.cap == cap } else { cap == WorldLineCap::Round };
                        let b = paint_pill_button(ui, label, selected, caps_enabled, tokens);
                        b.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, caps_enabled, selected, label));
                        let b = if caps_enabled { b } else { b.on_disabled_hover_text("Dotted lines always use round caps") };
                        remember(ui, id, &b);
                        if caps_enabled && b.clicked() {
                            opts.cap = cap;
                        }
                    }
                });
            });
    } else {
        Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_rects(ui.ctx(), LINE_STYLE_POPUP_IDS.iter().copied());
    }
}

fn line_arrows_popover(ui: &mut Ui, opts: &mut WorldLineOptions, visual_editing: bool, tokens: &Tokens) {
    let popup_id = Id::unique(LINE_ARROWS_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let resp = paint_dropdown_pill(
        ui,
        DropdownSpec {
            label: opts.arrows_label(),
            icon: None,
            max_width: 82.0,
            active: open || opts.has_arrows(),
            enabled: visual_editing,
            text_color: tokens.text,
        },
        tokens,
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_editing, "Arrowhead options"));
    let resp = attach_tooltip(resp, "Configure start and end arrowheads", visual_editing);
    remember(ui, "world.line.arrows", &resp);

    let mut shown = false;
    if visual_editing {
        Popup::from_toggle_button_response(&resp)
            .id(popup_id)
            .align(RectAlign::BOTTOM_START)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame(ui, Margin::same(10), tokens))
            .show(|ui| {
                shown = true;
                ui.set_width(168.0);
                ui.set_max_width(168.0);
                ui.spacing_mut().item_spacing = vec2(6.0, 5.0);
                line_arrows_body(ui, opts, tokens);
            });
    } else {
        Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_rects(ui.ctx(), LINE_ARROW_POPUP_IDS.iter().copied());
    }
}

fn line_arrows_body(ui: &mut Ui, opts: &mut WorldLineOptions, tokens: &Tokens) {
    ui.add(egui::Label::new(RichText::new("Arrowheads").size(11.0).color(tokens.text_dim)).selectable(false));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let start_resp = widgets::checkbox(ui, &mut opts.arrow_start, "Start");
        remember(ui, "world.line.arrowStart", &start_resp);
        let end_resp = widgets::checkbox(ui, &mut opts.arrow_end, "End");
        remember(ui, "world.line.arrowEnd", &end_resp);
    });
    let dims_enabled = opts.has_arrows();
    let row = |ui: &mut Ui, label: &str, value: &mut f32, range: std::ops::RangeInclusive<f32>, suffix: &str, id: &str, a11y: &str| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (lr, _) = ui.allocate_exact_size(vec2(64.0, 20.0), Sense::hover());
            ui.painter().text(
                lr.left_center(),
                Align2::LEFT_CENTER,
                label,
                FontId::proportional(11.5),
                if dims_enabled { tokens.text_dim } else { tokens.text_faint },
            );
            let resp = ui.add_enabled_ui(dims_enabled, |ui| widgets::compact_value_field(ui, value, range, suffix, 64.0, 20.0).accessible_name(a11y)).inner;
            remember(ui, id, &resp);
        });
    };
    row(ui, "Width", &mut opts.arrow_width, 1.0..=line::MAX_ARROW_SIZE, "px", "world.line.arrowWidth", "Arrowhead width");
    row(ui, "Length", &mut opts.arrow_length, 1.0..=line::MAX_ARROW_SIZE, "px", "world.line.arrowLength", "Arrowhead length");
    row(ui, "Concavity", &mut opts.arrow_concavity, 0.0..=100.0, "%", "world.line.arrowConcavity", "Arrowhead concavity");
}

fn shape_options_row(app: &mut PhotocraftApp, ui: &mut Ui, kind: WorldShapeKind, slider_w: f32, compact: bool, state: ButtonState, tokens: &Tokens) {
    let (idle, visual_editing) = (state.selected, state.enabled);
    let mut opts = app.ui.world.shape;
    opts.sanitize();
    let before = opts;

    for (mode, label, id, tip) in [
        (WorldShapeMode::Outline, "Outline", "world.shape.mode.outline", "Draw shape outline using foreground color"),
        (WorldShapeMode::Fill, "Fill", "world.shape.mode.fill", "Draw solid filled shape using foreground color"),
    ] {
        let selected = opts.mode == mode;
        let b = paint_pill_button(ui, label, selected, visual_editing, tokens);
        b.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, visual_editing, selected, label));
        let b = attach_tooltip(b, tip, visual_editing);
        remember(ui, id, &b);
        if visual_editing && b.clicked() {
            opts.mode = mode;
        }
    }

    let outline_enabled = visual_editing && opts.mode == WorldShapeMode::Outline;
    widgets::vline(ui, 18.0);
    let size_changed = size_control_with(
        ui,
        "world-studio-shape-size",
        slider_w,
        &mut opts.stroke_width,
        ("Outline size", "Outline size value", shape::DEFAULT_SHAPE_STROKE_WIDTH),
        outline_enabled,
        tokens,
    );

    widgets::vline(ui, 18.0);
    ui.add(egui::Label::new(RichText::new("Opac").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field(ui, &mut opts.opacity, "world.opacity", "Shape opacity", visual_editing);

    widgets::vline(ui, 18.0);
    shape_style_popover(ui, kind, &mut opts, outline_enabled, tokens);

    if kind.supports_corner_radius() {
        widgets::vline(ui, 18.0);
        let rad_label = if compact { "Rad" } else { "Radius" };
        ui.add(egui::Label::new(RichText::new(rad_label).size(11.5).color(tokens.text_dim)).selectable(false))
            .on_hover_text("Corner radius (0 px for sharp corners)");
        let rad_resp = ui
            .add_enabled_ui(visual_editing, |ui| {
                widgets::compact_value_field_prec(ui, &mut opts.corner_radius, 0.0..=shape::MAX_CORNER_RADIUS, "px", 48.0, 22.0, 0)
                    .accessible_name("Corner radius")
            })
            .inner
            .on_hover_text("Corner radius (0 px for sharp corners)");
        remember(ui, "world.shape.radius", &rad_resp);
    } else {
        forget_rect(ui.ctx(), "world.shape.radius");
    }

    widgets::vline(ui, 18.0);
    let locked = app.ui.world.tools.lock_width;
    let toggled = paint_lock_width_toggle(ui, locked, compact, visual_editing, tokens);
    if idle {
        opts.sanitize();
        if opts != before {
            app.ui.world.shape = opts;
            app.ui.world.message = None;
        }
    }
    sync_shape_lock_width(app, idle, if toggled { !locked } else { locked }, toggled, size_changed);
}

fn shape_style_popover(ui: &mut Ui, kind: WorldShapeKind, opts: &mut WorldShapeOptions, outline_enabled: bool, tokens: &Tokens) {
    let popup_id = Id::unique(SHAPE_STYLE_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let active = outline_enabled && (open || opts.style != WorldLineStyle::Solid || (kind.supports_joins() && opts.join != WorldShapeJoin::Miter));
    let r = paint_dropdown_pill(
        ui,
        DropdownSpec { label: opts.style.label(), icon: None, max_width: 78.0, active, enabled: outline_enabled, text_color: tokens.text },
        tokens,
    );
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, outline_enabled, "Outline style"));
    let tip = if outline_enabled { "Choose outline pattern (Solid, Dashed, Dotted) and corner joins" } else { "Outline style applies in Outline mode" };
    let resp = attach_tooltip(r, tip, outline_enabled);
    remember(ui, "world.shape.style", &resp);

    let mut shown = false;
    if outline_enabled {
        Popup::from_toggle_button_response(&resp)
            .id(popup_id)
            .align(RectAlign::BOTTOM_START)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame(ui, Margin::same(10), tokens))
            .show(|ui| {
                shown = true;
                ui.set_width(188.0);
                ui.set_max_width(188.0);
                ui.spacing_mut().item_spacing = vec2(4.0, 6.0);
                ui.add(egui::Label::new(RichText::new("Pattern").size(11.0).color(tokens.text_dim)).selectable(false));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (style, id) in [
                        (WorldLineStyle::Solid, "world.shape.style.solid"),
                        (WorldLineStyle::Dashed, "world.shape.style.dashed"),
                        (WorldLineStyle::Dotted, "world.shape.style.dotted"),
                    ] {
                        let selected = opts.style == style;
                        let b = paint_pill_button(ui, style.label(), selected, true, tokens);
                        b.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, style.label()));
                        remember(ui, id, &b);
                        if b.clicked() {
                            opts.style = style;
                        }
                    }
                });

                let joins_enabled = kind.supports_joins();
                ui.add(egui::Label::new(RichText::new("Corners").size(11.0).color(tokens.text_dim)).selectable(false));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (join, label, id) in [
                        (WorldShapeJoin::Miter, "Miter", "world.shape.join.miter"),
                        (WorldShapeJoin::Round, "Round", "world.shape.join.round"),
                        (WorldShapeJoin::Bevel, "Bevel", "world.shape.join.bevel"),
                    ] {
                        let selected = if joins_enabled { opts.join == join } else { join == WorldShapeJoin::Round };
                        let b = paint_pill_button(ui, label, selected, joins_enabled, tokens);
                        b.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, joins_enabled, selected, label));
                        let b = if joins_enabled { b } else { b.on_disabled_hover_text("Ellipses have no sharp corners") };
                        remember(ui, id, &b);
                        if joins_enabled && b.clicked() {
                            opts.join = join;
                        }
                    }
                });
            });
    } else {
        Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_rects(ui.ctx(), SHAPE_STYLE_POPUP_IDS.iter().copied());
    }
}

fn fill_options_row(app: &mut PhotocraftApp, ui: &mut Ui, visual_editing: bool, tokens: &Tokens) {
    let tol_label = ui.add(egui::Label::new(RichText::new("Tolerance").size(11.5).color(tokens.text_dim)).selectable(false));
    let mut tol_f = f32::from(app.ui.world.fill_tolerance);
    let spec = SliderSpec { label: "Fill tolerance", min: 0.0, max: 255.0, curve: None, reset: Some(32.0), wheel_step: Some(1.0), enabled: visual_editing };
    let s_resp = paint_horizontal_slider(ui, ui.scope_id().with("world-fill-tol"), 76.0, &mut tol_f, spec, tokens);
    if s_resp.changed() {
        app.ui.world.fill_tolerance = tol_f.round().clamp(0.0, 255.0) as u8;
    }
    let d_resp = ui
        .add_enabled(visual_editing, egui::DragValue::new(&mut app.ui.world.fill_tolerance).range(0..=255).speed(1.0))
        .labelled_by(tol_label.id)
        .accessible_name("Fill tolerance value");
    remember(ui, "world.fill.tolerance", &s_resp.union(d_resp));

    widgets::vline(ui, 18.0);
    let exp_label = ui
        .add(egui::Label::new(RichText::new("Expand").size(11.5).color(tokens.text_dim)).selectable(false))
        .on_hover_text("Expand fill under anti-aliased outlines (0-2 px)");
    let exp_resp = ui
        .add_enabled(visual_editing, egui::DragValue::new(&mut app.ui.world.fill_expand).range(0..=2).speed(0.1).suffix(" px"))
        .labelled_by(exp_label.id)
        .accessible_name("Fill expand pixels");
    remember(ui, "world.fill.expand", &exp_resp);

    widgets::vline(ui, 18.0);
    let aa_resp = ui
        .add_enabled_ui(visual_editing, |ui| widgets::checkbox(ui, &mut app.ui.world.fill_anti_alias, "AA"))
        .inner
        .on_hover_text("Anti-alias: smooth fill edges");
    remember(ui, "world.fill.antiAlias", &aa_resp);

    widgets::vline(ui, 18.0);
    let all_resp = ui
        .add_enabled_ui(visual_editing, |ui| widgets::checkbox(ui, &mut app.ui.world.fill_all_layers, "All layers"))
        .inner
        .on_hover_text("Use visible lines from all layers as fill boundaries");
    if all_resp.changed() {
        app.ui.world.fill_expand = photocraft_engine::world_flood_fill::FloodFillOptions::default_expand(app.ui.world.fill_all_layers);
    }
    remember(ui, "world.fill.allLayers", &all_resp);
}

fn preset_dropdown_button(app: &mut PhotocraftApp, ui: &mut Ui, max_width: f32, idle: bool, visual_editing: bool, tokens: &Tokens) {
    let active_preset = app.session.tools.current_preset.as_deref().filter(|s| !s.is_empty());
    let label = active_preset.unwrap_or("Preset");
    let open = app.ui.brush_picker.is_some();
    let resp = paint_dropdown_pill(ui, DropdownSpec { label, icon: None, max_width, active: open, enabled: visual_editing, text_color: tokens.text }, tokens);
    let tip = match active_preset {
        Some(name) => format!("Brush preset: {name} (click for picker, or right-click canvas for quick wheel)"),
        None => "Brush presets (right-click canvas for quick wheel)".to_owned(),
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_editing, "Brush presets"));
    let resp = attach_tooltip(resp, &tip, visual_editing);
    remember(ui, "world.brush.preset", &resp);
    remember(ui, "world.brush.presets", &resp);
    if visual_editing && resp.clicked() && idle {
        if open {
            crate::brush_picker::close(&mut app.ui);
        } else {
            crate::brush_picker::open(&mut app.ui, ui.ctx(), [resp.rect.left(), resp.rect.bottom()]);
        }
    }
}

fn brush_settings_label(canvas_w: f32) -> &'static str {
    if canvas_w >= 860.0 {
        "Brush Settings (F5)"
    } else if canvas_w >= 740.0 {
        "Brush Settings"
    } else {
        "Settings"
    }
}

fn f5_settings_button(app: &mut PhotocraftApp, ui: &mut Ui, canvas_w: f32, idle: bool, visual_editing: bool, tokens: &Tokens) {
    let open = app.ui.panels.brush_settings;
    let label = brush_settings_label(canvas_w);
    let tip = if open { "Close Brush Settings (F5)" } else { "Open Brush Settings (F5)" };
    let resp = paint_pill_button(ui, label, open, visual_editing, tokens);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, visual_editing, open, "Brush Settings"));
    let resp = attach_tooltip(resp, tip, visual_editing);
    remember(ui, "world.brush.settings", &resp);
    if visual_editing && resp.clicked() && idle {
        app.ui.panels.brush_settings = !open;
    }
}

fn size_control_sized(ui: &mut Ui, id_salt: &'static str, slider_w: f32, field_w: f32, brush_size: &mut f32, visual_editing: bool, tokens: &Tokens) -> bool {
    size_control_with_width(ui, id_salt, slider_w, field_w, brush_size, ("Brush size", "Brush size value", DEFAULT_BRUSH_SIZE), visual_editing, tokens)
}

fn size_control_with(
    ui: &mut Ui,
    id_salt: &'static str,
    slider_w: f32,
    size: &mut f32,
    meta: (&'static str, &'static str, f32),
    visual_editing: bool,
    tokens: &Tokens,
) -> bool {
    size_control_with_width(ui, id_salt, slider_w, 46.0, size, meta, visual_editing, tokens)
}

#[allow(clippy::too_many_arguments)]
fn size_control_with_width(
    ui: &mut Ui,
    id_salt: &'static str,
    slider_w: f32,
    field_w: f32,
    size: &mut f32,
    meta: (&'static str, &'static str, f32),
    visual_editing: bool,
    tokens: &Tokens,
) -> bool {
    let (label, value_name, reset) = meta;
    let label_color = if visual_editing { tokens.text_dim } else { tokens.text_faint };
    ui.add(egui::Label::new(RichText::new("Size").size(11.5).color(label_color)).selectable(false));
    let mut slider_val = size.clamp(1.0, SLIDER_MAX_BRUSH_SIZE);
    let spec = SliderSpec { label, min: 1.0, max: SLIDER_MAX_BRUSH_SIZE, curve: Some(3.0), reset: Some(reset), wheel_step: Some(1.0), enabled: visual_editing };
    let slider_resp = paint_horizontal_slider(ui, ui.scope_id().with(id_salt), slider_w, &mut slider_val, spec, tokens);
    if slider_resp.changed() {
        *size = slider_val.round();
    }
    let value_resp = ui
        .add_enabled_ui(visual_editing, |ui| {
            widgets::compact_value_field_prec(ui, size, 1.0..=MAX_BRUSH_SIZE, "", field_w, 22.0, 0).accessible_name(value_name)
        })
        .inner;
    ui.add(egui::Label::new(RichText::new("px").size(11.0).color(label_color)).selectable(false));
    let changed = slider_resp.changed() || value_resp.changed();
    remember(ui, "world.width", &slider_resp.union(value_resp));
    changed
}

fn percent_field(ui: &mut Ui, value: &mut f32, control_id: &str, name: &str, visual_editing: bool) -> egui::Response {
    percent_field_width(ui, value, control_id, name, 44.0, visual_editing)
}

fn percent_field_width(ui: &mut Ui, value: &mut f32, control_id: &str, name: &str, width: f32, visual_editing: bool) -> egui::Response {
    // Keep fractional percent intact while scrubbing (`compact_value_field` uses `speed = 0.5`),
    // otherwise 1 px/frame drags round right back to the previous integer every frame.
    let mut pct = value.clamp(0.0, 1.0) * 100.0;
    let resp = ui.add_enabled_ui(visual_editing, |ui| widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", width, 22.0).accessible_name(name)).inner;
    if resp.changed() {
        *value = (pct / 100.0).clamp(0.0, 1.0);
    }
    remember(ui, control_id, &resp);
    resp
}

fn lock_width_label(locked: bool, compact: bool) -> &'static str {
    match (locked, compact) {
        (true, false) => "Size: Canvas",
        (false, false) => "Size: Screen",
        (true, true) => "Canvas",
        (false, true) => "Screen",
    }
}

fn paint_lock_width_toggle(ui: &mut Ui, locked: bool, compact: bool, enabled: bool, tokens: &Tokens) -> bool {
    let label = lock_width_label(locked, compact);
    let font = FontId::proportional(11.0);
    let text_w = ui.painter().layout_no_wrap(label.to_owned(), font.clone(), tokens.text).size().x;
    let pad_l = 6.0;
    let icon_w = 12.0;
    let gap = 4.0;
    let pad_r = 7.0;
    let size = vec2(pad_l + icon_w + gap + text_w + pad_r, CONTROL_HEIGHT);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let (fill, border, ink) = if !enabled {
            (tokens.field, tokens.card_border, tokens.text_faint)
        } else if locked {
            (tokens.accent_soft, tokens.accent_border, tokens.accent_soft_text_pair(tokens.card).0)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, tokens.field_border, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, tokens.text)
        } else {
            (tokens.field, tokens.field_border, tokens.text)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let icon_rect = Rect::from_min_size(pos2(rect.left() + pad_l, rect.top()), vec2(icon_w, rect.height()));
        icons::paint(ui, icon_rect, if locked { "lock" } else { "lock-open" }, 11.5, ink);
        ui.painter().text(pos2(icon_rect.right() + gap, rect.center().y), Align2::LEFT_CENTER, label, font, ink);
    }
    let accessible = if locked { "Size: Canvas" } else { "Size: Screen" };
    let tip = if locked {
        "Stroke size locked to canvas: width stays fixed on the artwork as you zoom. Click for Size: Screen."
    } else {
        "Stroke size matches screen: width stays the same size on your monitor as you zoom. Click for Size: Canvas."
    };
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, locked, accessible));
    let resp = attach_tooltip(resp, tip, enabled);
    remember(ui, "world.brush.lockWidth", &resp);
    remember(ui, "world.lockWidth", &resp);
    enabled && resp.clicked()
}

fn commit_world_brush(app: &mut PhotocraftApp, ctx: &Context, before: &photocraft_paint::BrushSettings, brush: &photocraft_paint::BrushSettings, idle: bool) {
    if idle {
        let changed = before != brush;
        if changed {
            app.ui.world.message = None;
            crate::komaphone_presets::sync_from_session(app);
        }
        crate::brush_panel::commit_gesture(app, ctx, before, brush);
        if changed {
            crate::komaphone_presets::sync_from_session(app);
        }
    }
}

fn spatial_hud_pill(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect, snap: &HudSnapshot) -> Rect {
    let dock_visible = is_right_dock_visible(app);
    let anchor = PillAnchor {
        id: "world-spatial-hud",
        pivot: Align2::RIGHT_BOTTOM,
        pos: pos2(canvas_rect.right() - 10.0, canvas_rect.bottom() - 10.0),
        bounds: canvas_rect,
        margin: Margin::symmetric(8, 4),
    };
    let (rect, ()) = floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
        ui.horizontal(|ui| {
            ui.set_height(CONTROL_HEIGHT);
            ui.spacing_mut().item_spacing.x = 3.0;
            let visual_idle = !app.ui.world.has_stranded_draft();
            let idle = !app.ui.world.unfinished();

            if !dock_visible {
                hud_layers_button(app, ui, snap, visual_idle, tokens);
                widgets::vline(ui, 18.0);
            } else {
                forget_rects(ui.ctx(), ["world.hud.layer", "world.activeLayerBadge"]);
                Popup::close_id(ui.ctx(), Id::unique(HUD_LAYERS_POPUP_ID));
            }

            hud_bookmarks_button(app, ui, &snap.bookmarks, visual_idle, tokens);
            widgets::vline(ui, 18.0);

            let home_enabled = visual_idle && app.session.is_enabled("komaphone.world.home");
            let home_resp = paint_icon_button(ui, vec2(24.0, 24.0), "house", 14.0, ButtonState { selected: false, enabled: home_enabled }, tokens);
            home_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, home_enabled, "Reset view to canvas home"));
            let home_resp = attach_tooltip(home_resp, "Reset view to canvas home", home_enabled);
            remember(ui, "komaphone.world.home", &home_resp);
            if home_enabled && home_resp.clicked() && idle {
                run(app, "komaphone.world.home", json!({}));
            }
            widgets::vline(ui, 18.0);

            let zoom_font = theme::mono(11.0);
            let template_w = ui.painter().layout_no_wrap("Zoom 9,999.99×".to_owned(), zoom_font.clone(), tokens.text).size().x;
            let galley = ui.painter().layout_no_wrap(snap.scale_label.clone(), zoom_font, tokens.text);
            let slot_w = template_w.max(galley.size().x).ceil();
            let (zoom_rect, zoom_resp) = ui.allocate_exact_size(vec2(slot_w, CONTROL_HEIGHT), Sense::hover());
            if ui.is_rect_visible(zoom_rect) {
                let text_pos = pos2(zoom_rect.right() - galley.size().x, zoom_rect.center().y - galley.size().y * 0.5);
                ui.painter().galley(text_pos, galley, tokens.text);
            }
            zoom_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &snap.scale_label));
            let zoom_resp = zoom_resp.on_hover_text(format!("{UNBOUNDED_CANVAS_LABEL} - deep-zoom canvas without fixed pixel dimensions"));
            remember(ui, "world.zoom", &zoom_resp);
            remember(ui, "world.dimensions", &zoom_resp);
        });
    });
    rect
}

fn hud_layers_button(app: &mut PhotocraftApp, ui: &mut Ui, snap: &HudSnapshot, visual_idle: bool, tokens: &Tokens) {
    let active_layer = snap.active_layer;
    let layer = snap.layers.get(usize::from(active_layer));
    let locked = layer.is_some_and(|l| l.locked);
    let lock_alpha = layer.is_some_and(|l| l.lock_alpha);
    let blend_mode = layer.map_or(LayerBlendMode::Normal, |l| l.blend_mode);
    let active_hidden = is_layer_hidden(snap.hidden_mask, active_layer);
    let short_label = format!("Layer {}", usize::from(active_layer) + 1);
    let text_color = if locked {
        tokens.warning
    } else if active_hidden {
        tokens.text_dim
    } else {
        tokens.text
    };
    let popup_id = Id::unique(HUD_LAYERS_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let resp =
        paint_dropdown_pill(ui, DropdownSpec { label: &short_label, icon: Some("layers"), max_width: 96.0, active: open, enabled: true, text_color }, tokens);
    if snap.hidden_mask != 0 && ui.is_rect_visible(resp.rect) {
        ui.painter().circle_filled(pos2(resp.rect.right() - 4.5, resp.rect.top() + 4.5), 2.5, tokens.warning);
    }
    let layer_name = layer.map_or(short_label.as_str(), |l| l.name.as_str());
    let tip = format!(
        "Active layer: {layer_name} ({short_label} of 8) · {}{}{}{}",
        blend_mode.label(),
        if lock_alpha { " · Alpha locked" } else { "" },
        if locked { " - locked" } else { "" },
        if active_hidden { " - hidden" } else { "" }
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &short_label));
    let resp = attach_tooltip(resp, &tip, true);
    remember(ui, "world.hud.layer", &resp);
    remember(ui, "world.activeLayerBadge", &resp);

    let mut shown = false;
    Popup::from_toggle_button_response(&resp)
        .id(popup_id)
        .align(RectAlign::TOP_START)
        .align_alternatives(&[RectAlign::TOP_END, RectAlign::BOTTOM_START])
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(8), tokens))
        .show(|ui| {
            shown = true;
            hud_layers_popover_body(app, ui, snap, visual_idle, tokens);
        });
    if !shown {
        forget_hud_layer_popover_controls(ui.ctx());
    }
}

fn hud_layers_popover_body(app: &mut PhotocraftApp, ui: &mut Ui, snap: &HudSnapshot, visual_idle: bool, tokens: &Tokens) {
    ui.set_min_width(228.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(RichText::new("Layers (8)").strong().size(11.5).color(tokens.text)).selectable(false));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.small_button("Open panel").clicked() {
                app.ui.world.active_drawer = WorldDockTab::Draw;
                set_right_dock_visible(app, true);
                ui.close();
            }
        });
    });
    widgets::hairline(ui);
    let mut select_layer: Option<u8> = None;
    let mut toggle_hidden: Option<(u8, bool)> = None;
    let now = app.ui.world.last_time.unwrap_or_else(|| ui.input(|i| i.time));
    let display_order = app
        .session
        .worlds
        .active
        .as_ref()
        .map(|a| a.info.canvas)
        .and_then(|c| app.ui.world.pending_layer_order.filter(|(pc, _, _)| *pc == c).map(|(_, o, _)| o.to_vec()))
        .unwrap_or_else(|| snap.layer_order.clone());
    for &layer_id in display_order.iter().rev() {
        let Some(entry) = snap.layers.get(usize::from(layer_id)) else { continue };
        let flags =
            LayerRowFlags { layer_id, active: layer_id == snap.active_layer, hidden: is_layer_hidden(snap.hidden_mask, layer_id), enabled: visual_idle };
        let peers = super::collaborators::layer_peer_indicators(app, now, layer_id);
        let out = paint_hud_layer_row(ui, entry, flags, &peers, tokens);
        if out.select.is_some() {
            select_layer = out.select;
        }
        if out.toggle_hidden.is_some() {
            toggle_hidden = out.toggle_hidden;
        }
    }
    if snap.hidden_mask != 0 {
        ui.add_space(3.0);
        let count = snap.hidden_mask.count_ones();
        let show_all = ui
            .add_enabled(visual_idle, egui::Button::new(RichText::new(format!("{count} hidden (Show all)")).color(tokens.warning).size(11.5)))
            .on_hover_text("Layers hidden on your screen only. Click to show all.");
        remember(ui, "world.hiddenLayersBadge", &show_all);
        if show_all.clicked() && !app.ui.world.unfinished() {
            for idx in 0..8u8 {
                if is_layer_hidden(snap.hidden_mask, idx) {
                    run(app, "komaphone.world.setLayerHidden", json!({"layer": idx, "hidden": false}));
                }
            }
            ui.ctx().request_discard("world hud layers show all");
            ui.ctx().request_repaint();
        }
    } else {
        forget_rect(ui.ctx(), "world.hiddenLayersBadge");
    }
    if !app.ui.world.unfinished() {
        if let Some((layer_id, hidden)) = toggle_hidden {
            run(app, "komaphone.world.setLayerHidden", json!({"layer": layer_id, "hidden": hidden}));
            ui.ctx().request_discard("world hud layer hidden");
            ui.ctx().request_repaint();
        } else if let Some(layer_id) = select_layer {
            run(app, "komaphone.world.setActiveLayer", json!({"layer": layer_id}));
            ui.ctx().request_discard("world hud layer select");
            ui.ctx().request_repaint();
        }
    }
}

fn forget_hud_layer_popover_controls(ctx: &Context) {
    forget_rect(ctx, "world.hiddenLayersBadge");
    for idx in 0..8u8 {
        forget_rect(ctx, &format!("world.layer.{idx}.eye"));
        forget_rect(ctx, &format!("world.layer.{idx}.select"));
    }
}

struct LayerRowFlags {
    layer_id: u8,
    active: bool,
    hidden: bool,
    enabled: bool,
}

#[derive(Default)]
struct LayerRowOutput {
    select: Option<u8>,
    toggle_hidden: Option<(u8, bool)>,
}

fn paint_hud_layer_row(
    ui: &mut Ui,
    entry: &WorldLayer,
    flags: LayerRowFlags,
    peers: &[super::collaborators::LayerPeerIndicator],
    tokens: &Tokens,
) -> LayerRowOutput {
    let mut out = LayerRowOutput::default();
    let width = ui.available_width().max(160.0);
    let (row_rect, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
    let base_id = ui.scope_id().with(("world-hud-layer", flags.layer_id));
    let eye_rect = Rect::from_min_size(pos2(row_rect.left() + 2.0, row_rect.center().y - 10.0), vec2(20.0, 20.0));
    let body_rect = Rect::from_min_max(pos2(eye_rect.right() + 3.0, row_rect.top()), row_rect.max);
    let sense = if flags.enabled { Sense::click() } else { Sense::hover() };
    let eye_resp = ui.interact(eye_rect, base_id.with("eye"), sense);
    let body_resp = ui.interact(body_rect, base_id.with("body"), sense);

    if ui.is_rect_visible(row_rect) {
        if flags.active {
            ui.painter().rect_filled(row_rect, CornerRadius::same(CHIP_RADIUS), tokens.accent_soft);
        } else if body_resp.hovered() {
            ui.painter().rect_filled(row_rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let active_colors = flags.active.then(|| {
            let (fg, meta) = tokens.accent_soft_text_pair(tokens.card);
            let bg = theme::composite_over(tokens.accent_soft, tokens.card);
            let lock_active = if theme::contrast_ratio(tokens.warning, bg) >= 3.0 { tokens.warning } else { fg };
            (fg, meta, lock_active)
        });
        let eye_tint = if let Some((fg, meta, _)) = active_colors {
            if flags.hidden { meta } else { fg }
        } else if flags.hidden {
            tokens.text_faint
        } else {
            tokens.text
        };
        icons::paint(ui, eye_rect, if flags.hidden { "eye-off" } else { "eye" }, 12.5, eye_tint);

        let mut right_edge = body_rect.right() - 2.0;
        if entry.locked {
            let lock_tint = active_colors.map_or(tokens.warning, |(_, _, lock_active)| lock_active);
            let lock_rect = Rect::from_min_size(pos2(right_edge - 14.0, row_rect.center().y - 6.0), vec2(12.0, 12.0));
            icons::paint(ui, lock_rect, "lock", 11.0, lock_tint);
            right_edge -= 16.0;
        }
        if entry.lock_alpha {
            let alpha_tint = if let Some((fg, meta, _)) = active_colors {
                if entry.locked { meta } else { fg }
            } else if entry.locked {
                tokens.text_faint
            } else {
                tokens.text_dim
            };
            let alpha_rect = Rect::from_min_size(pos2(right_edge - 13.0, row_rect.center().y - 6.0), vec2(12.0, 12.0));
            icons::paint(ui, alpha_rect, "grid-3x3", 11.5, alpha_tint);
            right_edge -= 17.0;
        }
        if !entry.blend_mode.is_normal() {
            let badge_color = active_colors.map_or(tokens.text_dim, |(_, meta, _)| meta);
            let badge_galley = ui.painter().layout_no_wrap(entry.blend_mode.short_badge().to_owned(), FontId::proportional(10.0), badge_color);
            let badge_w = badge_galley.size().x;
            ui.painter().galley(pos2(right_edge - badge_w - 2.0, row_rect.center().y - badge_galley.size().y * 0.5), badge_galley, badge_color);
            right_edge -= badge_w + 7.0;
        }

        let text_color = if let Some((fg, meta, _)) = active_colors {
            if flags.hidden { meta } else { fg }
        } else if flags.hidden {
            tokens.text_faint
        } else {
            tokens.text_dim
        };
        let dots_w = if peers.is_empty() { 0.0 } else { (peers.len() as f32) * 8.0 + 6.0 };
        if !peers.is_empty() {
            let row_bg = if flags.active { theme::composite_over(tokens.accent_soft, tokens.card) } else { tokens.card };
            let mut dot_x = right_edge - 5.0;
            for peer in peers.iter().rev() {
                super::collaborators::paint_layer_peer_dot(ui.painter(), pos2(dot_x, row_rect.center().y), peer, row_bg, text_color);
                dot_x -= 8.0;
            }
            right_edge -= dots_w;
        }

        let text_w = (right_edge - body_rect.left() - 2.0).max(16.0);
        let font = if flags.active { theme::semibold(11.5) } else { FontId::proportional(11.5) };
        let galley = crate::tab_strip::elided(ui, &entry.name, font, text_color, text_w);
        ui.painter().galley(pos2(body_rect.left(), row_rect.center().y - galley.size().y * 0.5), galley, text_color);
    }
    let pct = (entry.opacity.clamp(0.0, 1.0) * 100.0).round() as u32;
    let peer_note = super::collaborators::format_layer_peer_tooltip(peers);
    let tip = format!(
        "{} · {} · {pct}%{}{}{}{peer_note}",
        entry.name,
        entry.blend_mode.label(),
        if entry.lock_alpha { " · Alpha locked" } else { "" },
        if entry.locked { " · Locked" } else { "" },
        if flags.hidden { " · Hidden locally" } else { "" }
    );
    let body_resp = body_resp.on_hover_text(tip);
    remember(ui, &format!("world.layer.{}.eye", flags.layer_id), &eye_resp);
    remember(ui, &format!("world.layer.{}.select", flags.layer_id), &body_resp);
    if flags.enabled && eye_resp.clicked() {
        out.toggle_hidden = Some((flags.layer_id, !flags.hidden));
    } else if flags.enabled && body_resp.clicked() {
        out.select = Some(flags.layer_id);
    }
    out
}

fn hud_bookmarks_button(app: &mut PhotocraftApp, ui: &mut Ui, bookmarks: &[scene::Bookmark], visual_idle: bool, tokens: &Tokens) {
    let popup_id = Id::unique(HUD_BOOKMARKS_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let resp = paint_dropdown_pill(
        ui,
        DropdownSpec { label: "Bookmarks", icon: Some("star"), max_width: 112.0, active: open, enabled: true, text_color: tokens.text },
        tokens,
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Bookmarks"));
    let resp = attach_tooltip(resp, "Jump to a saved bookmark", true);
    remember(ui, "world.hud.bookmarks", &resp);

    Popup::from_toggle_button_response(&resp)
        .id(popup_id)
        .align(RectAlign::TOP_END)
        .align_alternatives(&[RectAlign::TOP_START, RectAlign::BOTTOM_END])
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(8), tokens))
        .show(|ui| {
            hud_bookmarks_popover_body(app, ui, bookmarks, visual_idle, tokens);
        });
}

fn hud_bookmarks_popover_body(app: &mut PhotocraftApp, ui: &mut Ui, bookmarks: &[scene::Bookmark], visual_idle: bool, tokens: &Tokens) {
    ui.set_min_width(196.0);
    ui.set_max_width(256.0);
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.add(egui::Label::new(RichText::new("Bookmarks").strong().size(11.5).color(tokens.text)).selectable(false));
    if bookmarks.is_empty() {
        ui.add(egui::Label::new(RichText::new("No bookmarks saved yet.").size(11.5).color(tokens.text_dim)).selectable(false));
    } else {
        let mut go_target: Option<(String, bool)> = None;
        egui::ScrollArea::vertical().id_salt("world-hud-bookmarks-scroll").max_height(210.0).auto_shrink([false, true]).show(ui, |ui| {
            for bm in bookmarks {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let fly = paint_pill_button(ui, "Fly", false, visual_idle, tokens).on_hover_text("Auto-zoom smoothly to bookmark");
                        if visual_idle && fly.clicked() {
                            go_target = Some((bm.name.clone(), true));
                        }
                        let max_w = ui.available_width().max(40.0);
                        let jump = ui
                            .add_enabled(
                                visual_idle,
                                egui::Button::selectable(false, RichText::new(&bm.name).size(11.5)).truncate().min_size(vec2(max_w, 22.0)),
                            )
                            .on_hover_text(&bm.name);
                        if visual_idle && jump.clicked() {
                            go_target = Some((bm.name.clone(), false));
                        }
                    });
                });
            }
        });
        if let Some((name, animate)) = go_target
            && !app.ui.world.unfinished()
        {
            let params = if animate { json!({"name": name, "animate": true}) } else { json!({"name": name}) };
            run(app, "komaphone.world.go", params);
            ui.close();
        }
    }
    widgets::hairline(ui);
    if ui.button("Manage bookmarks...").clicked() {
        app.ui.world.active_drawer = WorldDockTab::World;
        set_right_dock_visible(app, true);
        ui.close();
    }
}

fn transport_pill(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect, transport: &ActiveTransport, spatial_rect: Rect) -> Rect {
    let default_w: f32 = match transport {
        ActiveTransport::Review(_) => 440.0,
        ActiveTransport::Tour { .. } => 330.0,
        ActiveTransport::Flight(_) => 230.0,
    };
    let est_w = ctx.data(|d| d.get_temp::<f32>(Id::unique(TRANSPORT_WIDTH_ID))).unwrap_or(default_w).max(default_w);
    let cx = canvas_rect.center().x;
    let half = est_w * 0.5 + 8.0;
    let collides_right = spatial_rect.left() < cx + half;
    let bottom_y = if collides_right { (spatial_rect.top() - 8.0).max(canvas_rect.top() + 52.0) } else { canvas_rect.bottom() - 10.0 };

    let dock_visible = is_right_dock_visible(app);
    let anchor =
        PillAnchor { id: "world-transport-pill", pivot: Align2::CENTER_BOTTOM, pos: pos2(cx, bottom_y), bounds: canvas_rect, margin: Margin::symmetric(10, 5) };
    let (rect, ()) = floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
        let resp = ui.horizontal(|ui| {
            ui.set_height(CONTROL_HEIGHT);
            ui.spacing_mut().item_spacing.x = 5.0;
            let visual_idle = !app.ui.world.has_stranded_draft();
            let idle = !app.ui.world.unfinished();
            match transport {
                ActiveTransport::Review(interval) => {
                    transport_review_row(app, ui, interval, ButtonState { selected: idle, enabled: visual_idle }, dock_visible, tokens)
                }
                ActiveTransport::Tour { name, playback, duration_ms } => {
                    let meta = TourMeta { name, playback, duration_ms: *duration_ms, dock_visible };
                    transport_tour_row(app, ui, meta, ButtonState { selected: idle, enabled: visual_idle }, tokens);
                }
                ActiveTransport::Flight(flight) => transport_flight_row(app, ui, flight, ButtonState { selected: idle, enabled: visual_idle }, tokens),
            }
        });
        remember(ui, "world.transport.pill", &resp.response);
    });
    ctx.data_mut(|d| d.insert_temp::<f32>(Id::unique(TRANSPORT_WIDTH_ID), rect.width()));
    rect
}

fn transport_review_row(app: &mut PhotocraftApp, ui: &mut Ui, interval: &Interval, state: ButtonState, dock_visible: bool, tokens: &Tokens) {
    let (idle, visual_idle) = (state.selected, state.enabled);
    let has_full_history = app.session.worlds.active.as_ref().is_some_and(|a| a.canonical.has_full_history());
    let loading_history = !has_full_history && app.session.worlds.active.as_ref().is_some_and(|a| app.session.worlds.world_history_loading(a.info.canvas));
    let review_color = if theme::contrast_ratio(tokens.text, tokens.card) >= 4.5 { tokens.text } else { tokens.accent_text };
    let review_label = ui.add(egui::Label::new(RichText::new("Review").strong().size(11.5).color(review_color)).selectable(false));
    let done = interval.position.saturating_sub(interval.start_exclusive);
    let total = interval.total_revisions();
    let has_range = total > 0;
    let can_ctl = visual_idle && app.session.is_enabled("komaphone.world.review.control");
    let can_step = can_ctl && has_full_history && has_range;
    let play_resp = paint_icon_button(
        ui,
        vec2(24.0, 24.0),
        if interval.playing { "pause" } else { "play" },
        12.0,
        ButtonState { selected: false, enabled: can_step },
        tokens,
    );
    let play_tip = if !has_range {
        "No changes in this review range"
    } else if !has_full_history {
        if loading_history { "Loading earlier history for review…" } else { "Load earlier history in the World panel to play back" }
    } else if interval.playing {
        "Pause review playback"
    } else {
        "Play review playback"
    };
    play_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_step, play_tip));
    let play_resp = attach_tooltip(play_resp, play_tip, can_step);
    remember(ui, "world.transport.playPause", &play_resp);
    if can_step && play_resp.clicked() && idle {
        run(app, "komaphone.world.review.control", json!({"state": if interval.playing { "pause" } else { "play" }}));
    }

    if has_range {
        let mut pos = interval.position;
        let scrub_resp = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = 96.0;
                ui.add_enabled(
                    visual_idle && has_full_history,
                    egui::Slider::new(&mut pos, interval.start_exclusive..=interval.end_inclusive).show_value(false),
                )
                .labelled_by(review_label.id)
                .on_hover_text(if has_full_history { "Scrub review playback" } else { play_tip })
            })
            .inner;
        remember(ui, "world.transport.scrub", &scrub_resp);
        if !dock_visible {
            remember(ui, "world.review.scrub", &scrub_resp);
        }
        if scrub_resp.changed() && idle && has_full_history {
            run(app, "komaphone.world.review.scrub", json!({"revision": pos}));
        }
    } else {
        forget_rect(ui.ctx(), "world.transport.scrub");
        if !dock_visible {
            forget_rect(ui.ctx(), "world.review.scrub");
        }
        ui.add(egui::Label::new(RichText::new("No changes in range").size(10.5).color(tokens.text_dim)).selectable(false));
    }

    paint_review_counter(ui, done, total, tokens);

    let speed_popup_id = Id::unique(HUD_REVIEW_SPEED_POPUP_ID);
    let speed_open = can_step && Popup::is_id_open(ui.ctx(), speed_popup_id);
    let speed_label = format_speed(interval.speed);
    let speed_resp = paint_review_speed_pill(ui, &speed_label, speed_open, can_step, tokens);
    let speed_tip = if can_step { "Playback speed (click for slider and presets)" } else { play_tip };
    speed_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_step, speed_tip));
    let speed_resp = attach_tooltip(speed_resp, speed_tip, can_step);
    remember(ui, "world.transport.speed", &speed_resp);
    if !dock_visible {
        remember(ui, "world.review.speed", &speed_resp);
    }
    if can_step {
        let mut shown = false;
        let popup_resp = Popup::from_toggle_button_response(&speed_resp)
            .id(speed_popup_id)
            .width(HUD_REVIEW_SPEED_POPOVER_W + 18.0)
            .align(RectAlign::TOP)
            .align_alternatives(&[RectAlign::TOP_END, RectAlign::TOP_START, RectAlign::BOTTOM])
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame(ui, Margin::same(8), tokens))
            .show(|ui| {
                shown = true;
                hud_review_speed_popover_body(app, ui, interval, idle, tokens);
            });
        if let Some(inner) = popup_resp {
            mark_obscured(app, inner.response.rect);
        }
        if !shown {
            forget_review_speed_popover(ui.ctx(), false);
        }
    } else {
        forget_review_speed_popover(ui.ctx(), true);
    }

    let can_seen = visual_idle && app.session.is_enabled("komaphone.world.review.markSeen");
    let seen_resp = paint_pill_button(ui, "Mark seen", false, can_seen, tokens);
    let seen_resp = attach_tooltip(seen_resp, "Mark these changes seen", can_seen);
    remember(ui, "world.transport.markSeen", &seen_resp);
    if !dock_visible {
        remember(ui, "komaphone.world.review.markSeen", &seen_resp);
    }
    if can_seen && seen_resp.clicked() && idle {
        run(app, "komaphone.world.review.markSeen", json!({}));
    }

    let exit_resp = paint_pill_button(ui, "Exit", false, can_ctl, tokens);
    let exit_resp = attach_tooltip(exit_resp, "Exit review and resume drawing", can_ctl);
    remember(ui, "world.transport.exit", &exit_resp);
    if can_ctl && exit_resp.clicked() && idle {
        run(app, "komaphone.world.review.control", json!({"state": "cancel"}));
    }
}

const HUD_REVIEW_SPEED_POPOVER_W: f32 = 264.0;

fn decimal_digit_count(mut n: u64) -> usize {
    let mut digits = 1usize;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

fn review_counter_slot_width(ui: &Ui, total: u64, font: &FontId) -> f32 {
    let digits = decimal_digit_count(total);
    let mut max_w = 0.0_f32;
    for ch in ['0', '8', '9'] {
        let mut part = String::with_capacity(digits);
        for _ in 0..digits {
            part.push(ch);
        }
        let sample = format!("{part}/{part}");
        let w = ui.painter().layout_no_wrap(sample, font.clone(), Color32::WHITE).size().x;
        max_w = max_w.max(w);
    }
    let exact = ui.painter().layout_no_wrap(format!("{total}/{total}"), font.clone(), Color32::WHITE).size().x;
    (max_w.max(exact) + 2.0).ceil()
}

fn paint_review_counter(ui: &mut Ui, done: u64, total: u64, tokens: &Tokens) {
    let font = theme::mono(10.5);
    let slot_w = review_counter_slot_width(ui, total, &font);
    let text = format!("{done}/{total}");
    let (rect, resp) = ui.allocate_exact_size(vec2(slot_w, CONTROL_HEIGHT), Sense::hover());
    if ui.is_rect_visible(rect) {
        let galley = ui.painter().layout_no_wrap(text.clone(), font, tokens.text_dim);
        let text_x = (rect.right() - 1.0 - galley.size().x).max(rect.left());
        let text_y = rect.center().y - galley.size().y * 0.5;
        ui.painter().with_clip_rect(rect.intersect(ui.clip_rect())).galley(pos2(text_x, text_y), galley, tokens.text_dim);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text.as_str()));
}

fn review_speed_pill_width(ui: &Ui) -> f32 {
    let font = FontId::proportional(11.0);
    let max_text_w = ["0.25x", "8.88x", "9.99x", "12.5x", "1024x", "4096x", "8888x"]
        .into_iter()
        .map(|sample| ui.painter().layout_no_wrap(sample.to_owned(), font.clone(), Color32::WHITE).size().x)
        .fold(0.0_f32, f32::max);
    (max_text_w + 14.0).ceil().max(52.0)
}

fn paint_review_speed_pill(ui: &mut Ui, label: &str, selected: bool, enabled: bool, tokens: &Tokens) -> Response {
    let enabled = enabled && ui.is_enabled();
    let width = review_speed_pill_width(ui);
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), sense);
    if ui.is_rect_visible(rect) {
        let (fill, border, text_color) = if !enabled {
            (tokens.field, tokens.card_border, tokens.text_faint)
        } else if selected {
            (tokens.primary_bg, tokens.accent_border, tokens.primary_text)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, tokens.field_border, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, tokens.text)
        } else {
            (tokens.field, tokens.field_border, tokens.text)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let text_clip = rect.shrink2(vec2(3.0, 0.0)).intersect(ui.clip_rect());
        ui.painter().with_clip_rect(text_clip).galley_with_override_text_color(rect.center() - galley.size() * 0.5, galley, text_color);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    resp
}

#[derive(Clone, Copy)]
struct TourMeta<'a> {
    name: &'a str,
    playback: &'a TourPlayback,
    duration_ms: u64,
    dock_visible: bool,
}

fn transport_tour_row(app: &mut PhotocraftApp, ui: &mut Ui, meta: TourMeta<'_>, state: ButtonState, tokens: &Tokens) {
    forget_rects(ui.ctx(), ["world.transport.speed", "world.transport.markSeen"]);
    forget_review_speed_popover(ui.ctx(), true);
    let (idle, visual_idle) = (state.selected, state.enabled);
    let title = if meta.name.is_empty() { "Tour" } else { meta.name };
    let galley = crate::tab_strip::elided(ui, title, theme::semibold(11.5), tokens.text, 88.0);
    let (tr, tour_label) = ui.allocate_exact_size(vec2(galley.size().x, 18.0), Sense::hover());
    tour_label.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
    ui.painter().galley(pos2(tr.left(), tr.center().y - galley.size().y * 0.5), galley, tokens.text);

    let can_ctl = visual_idle && app.session.is_enabled("komaphone.world.tour.control");
    let playing = meta.playback.playing;
    let play_tip = if playing { "Pause tour" } else { "Resume tour" };
    let play_resp =
        paint_icon_button(ui, vec2(24.0, 24.0), if playing { "pause" } else { "play" }, 12.0, ButtonState { selected: false, enabled: can_ctl }, tokens);
    play_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_ctl, play_tip));
    let play_resp = attach_tooltip(play_resp, play_tip, can_ctl);
    remember(ui, "world.transport.playPause", &play_resp);
    if can_ctl && play_resp.clicked() && idle {
        run(app, "komaphone.world.tour.control", json!({"state": if playing { "pause" } else { "resume" }}));
    }

    let mut elapsed = meta.playback.elapsed_ms.min(meta.duration_ms);
    let scrub_resp = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = 104.0;
            ui.add_enabled(can_ctl, egui::Slider::new(&mut elapsed, 0..=meta.duration_ms).show_value(false))
                .labelled_by(tour_label.id)
                .on_hover_text("Scrub tour playback")
        })
        .inner;
    remember(ui, "world.transport.scrub", &scrub_resp);
    if !meta.dock_visible {
        remember(ui, "world.tour.scrub", &scrub_resp);
    }
    if scrub_resp.changed() && idle {
        run(app, "komaphone.world.tour.control", json!({"state": "pause", "elapsed_ms": elapsed}));
    }

    let time_text = format!("{:.1}/{:.1}s", meta.playback.elapsed_ms as f64 / 1000.0, meta.duration_ms as f64 / 1000.0);
    ui.add(egui::Label::new(RichText::new(time_text).font(theme::mono(10.5)).color(tokens.text_dim)).selectable(false));

    let exit_resp = paint_pill_button(ui, "Exit", false, can_ctl, tokens);
    let exit_resp = attach_tooltip(exit_resp, "Stop tour playback", can_ctl);
    remember(ui, "world.transport.exit", &exit_resp);
    if can_ctl && exit_resp.clicked() && idle {
        run(app, "komaphone.world.tour.control", json!({"state": "cancel"}));
    }
}

fn transport_flight_row(app: &mut PhotocraftApp, ui: &mut Ui, flight: &Flight, state: ButtonState, tokens: &Tokens) {
    forget_rects(ui.ctx(), ["world.transport.scrub", "world.transport.speed", "world.transport.markSeen"]);
    forget_review_speed_popover(ui.ctx(), true);
    let (idle, visual_idle) = (state.selected, state.enabled);
    ui.add(egui::Label::new(RichText::new("Flying...").size(11.5).color(tokens.text)).selectable(false));

    let can_ctl = visual_idle && app.session.is_enabled("komaphone.world.flight");
    let play_resp =
        paint_icon_button(ui, vec2(24.0, 24.0), if flight.paused { "play" } else { "pause" }, 12.0, ButtonState { selected: false, enabled: can_ctl }, tokens);
    let play_resp = attach_tooltip(play_resp, if flight.paused { "Resume flight" } else { "Pause flight" }, can_ctl);
    remember(ui, "world.transport.playPause", &play_resp);
    if can_ctl && play_resp.clicked() && idle {
        run(app, "komaphone.world.flight", json!({"state": if flight.paused { "resume" } else { "pause" }}));
    }

    let frac = if flight.duration > 0.0 && flight.elapsed.is_finite() && flight.duration.is_finite() {
        (flight.elapsed / flight.duration).clamp(0.0, 1.0) as f32
    } else {
        1.0
    };
    let (bar_rect, _) = ui.allocate_exact_size(vec2(68.0, 6.0), Sense::hover());
    ui.painter().rect(bar_rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
    let fill_w = (bar_rect.width() * frac).max(0.0);
    if fill_w > 0.5 {
        let filled = Rect::from_min_size(bar_rect.min, vec2(fill_w, bar_rect.height()));
        ui.painter().rect_filled(filled, CornerRadius::same(CHIP_RADIUS), tokens.accent);
    }

    let cancel_resp = paint_pill_button(ui, "Cancel", false, can_ctl, tokens);
    let cancel_resp = attach_tooltip(cancel_resp, "Cancel camera flight", can_ctl);
    remember(ui, "world.transport.exit", &cancel_resp);
    if can_ctl && cancel_resp.clicked() && idle {
        run(app, "komaphone.world.flight", json!({"state": "cancel"}));
    }
}

fn reopen_dock_handle(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect) {
    let tokens = Tokens::get(ctx);
    let disable = app.ui.world.close_prompt;
    let pos = pos2(canvas_rect.right() - 6.0, canvas_rect.top() + 50.0);
    let resp = Area::new(Id::unique("world-dock-reopen-handle"))
        .fade_in(false)
        .order(Order::Middle)
        .pivot(Align2::RIGHT_TOP)
        .fixed_pos(pos)
        .movable(false)
        .sense(Sense::click())
        .constrain_to(canvas_rect)
        .show(ctx, |ui| {
            if disable {
                ui.disable();
            }
            let (rect, btn) = ui.allocate_exact_size(vec2(26.0, 36.0), Sense::click());
            if ui.is_rect_visible(rect) {
                let fill = if btn.is_pointer_button_down_on() {
                    tokens.pressed
                } else if btn.hovered() {
                    tokens.hover
                } else {
                    tokens.card
                };
                let border = if btn.hovered() { tokens.accent_border } else { tokens.card_border };
                ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
                icons::paint(ui, rect, "chevrons-left", 14.0, if btn.hovered() { tokens.text } else { tokens.icon });
            }
            btn.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !disable, "Show Draw & World panel"));
            let btn = attach_tooltip(btn, "Show Draw & World panel", !disable);
            remember(ui, "world.sidebar.toggle", &btn);
            if btn.clicked() {
                set_right_dock_visible(app, true);
            }
        });
    mark_obscured(app, resp.response.rect);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    LocalMessage,
    WorldNotice,
    Error,
}

fn transient_toast(app: &mut PhotocraftApp, ctx: &Context, bounds: Rect, bottom_y: f32) {
    let status_text = full_status_text(app);
    let candidate = match (app.ui.world.message.as_deref(), app.session.worlds.error.as_deref(), app.session.worlds.notice.as_deref()) {
        (Some(msg), _, _) if !msg.is_empty() && msg != status_text.as_str() => Some((msg.to_owned(), ToastKind::LocalMessage)),
        (_, Some(err), _) if !err.is_empty() && err != status_text.as_str() => Some((err.to_owned(), ToastKind::Error)),
        (_, _, Some(notice)) if !notice.is_empty() && notice != status_text.as_str() => Some((notice.to_owned(), ToastKind::WorldNotice)),
        _ => None,
    };
    let dismissed_key = Id::unique(TOAST_DISMISSED_ID);
    let Some((text, kind)) = candidate else {
        ctx.data_mut(|d| d.remove::<String>(dismissed_key));
        forget_rects(ctx, ["world.toast", "world.toast.dismiss"]);
        return;
    };
    if kind == ToastKind::Error {
        let dismissed = ctx.data(|d| d.get_temp::<String>(dismissed_key));
        if dismissed.as_deref() == Some(text.as_str()) {
            forget_rects(ctx, ["world.toast", "world.toast.dismiss"]);
            return;
        }
    }

    let tokens = Tokens::get(ctx);
    let accent = match kind {
        ToastKind::LocalMessage => tokens.warning,
        ToastKind::WorldNotice => tokens.accent,
        ToastKind::Error => tokens.danger,
    };
    let icon_name = if kind == ToastKind::Error { "triangle-alert" } else { "info" };
    let max_w = (bounds.width() - 48.0).clamp(180.0, 560.0);
    let text_max_w = (max_w - 60.0).max(80.0);
    let frame =
        Frame::NONE.fill(tokens.card).stroke(Stroke::new(1.0, accent)).corner_radius(CornerRadius::same(CONTROL_RADIUS)).inner_margin(Margin::symmetric(8, 5));
    let mut dismiss = false;
    let resp = Area::new(Id::unique("world-toast"))
        .fade_in(false)
        .order(Order::Middle)
        .pivot(Align2::CENTER_BOTTOM)
        .fixed_pos(pos2(bounds.center().x, bottom_y.max(bounds.top() + 36.0)))
        .movable(false)
        .sense(Sense::click())
        .constrain_to(bounds)
        .show(ctx, |ui| {
            let framed = frame.show(ui, |ui| {
                ui.set_max_width(max_w);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (ir, _) = ui.allocate_exact_size(vec2(14.0, 18.0), Sense::hover());
                    icons::paint(ui, ir, icon_name, 13.0, accent);
                    let galley = ui.painter().layout(text.clone(), FontId::proportional(11.5), tokens.text, text_max_w);
                    let text_size = vec2(galley.size().x.min(text_max_w), galley.size().y.max(18.0));
                    let (tr, label_resp) = ui.allocate_exact_size(text_size, Sense::hover());
                    let text_y = tr.center().y - galley.size().y * 0.5;
                    ui.painter().galley(pos2(tr.left(), text_y), galley, tokens.text);
                    label_resp.on_hover_text(&text);
                    let x_resp = paint_icon_button(ui, vec2(18.0, 18.0), "x", 11.0, ButtonState { selected: false, enabled: true }, &tokens);
                    let x_resp = attach_tooltip(x_resp, "Dismiss", true);
                    remember(ui, "world.toast.dismiss", &x_resp);
                    if kind == ToastKind::WorldNotice && !Popup::is_id_open(ui.ctx(), Id::unique(SYNC_POPUP_ID)) {
                        remember(ui, "world.notice.dismiss", &x_resp);
                    }
                    if x_resp.clicked() {
                        dismiss = true;
                    }
                });
            });
            remember(ui, "world.toast", &framed.response);
        });
    mark_obscured(app, resp.response.rect);
    if dismiss {
        match kind {
            ToastKind::LocalMessage => app.ui.world.message = None,
            ToastKind::WorldNotice => super::clear_world_notice(app),
            ToastKind::Error => {
                ctx.data_mut(|d| d.insert_temp::<String>(dismissed_key, text));
            }
        }
    }
}

// ------------------------------------------------------------------ 4. Disconnected / Empty State

/// Centered Krita-matte sign-in card (when disconnected in Shared mode), calm loading indicator
/// (when a canvas open is in flight), or empty-canvas chooser.
pub(super) fn disconnected_or_empty_state(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    if app.session.worlds.is_local() {
        forget_rect(ui.ctx(), "world.disconnected.signIn");
        if app.session.worlds.ready() {
            if app.session.worlds.is_opening_canvas() {
                forget_rect(ui.ctx(), "world.empty.gallery");
                if !app.ui.world.canvas_gallery_open {
                    forget_rects(ui.ctx(), ["world.name", "komaphone.world.create"]);
                }
                opening_canvas_indicator(ui, &tokens);
            } else {
                empty_canvas_card(app, ui, true, &tokens);
            }
        } else {
            forget_rect(ui.ctx(), "world.empty.gallery");
            if !app.ui.world.canvas_gallery_open {
                forget_rects(ui.ctx(), ["world.name", "komaphone.world.create"]);
            }
            local_unavailable_card(ui, &tokens);
        }
    } else if !app.session.worlds.connected() {
        forget_rect(ui.ctx(), "world.empty.gallery");
        if !app.ui.world.canvas_gallery_open {
            forget_rects(ui.ctx(), ["world.name", "komaphone.world.create"]);
        }
        disconnected_card(app, ui, &tokens);
    } else {
        forget_rect(ui.ctx(), "world.disconnected.signIn");
        if app.session.worlds.is_opening_canvas() {
            forget_rect(ui.ctx(), "world.empty.gallery");
            if !app.ui.world.canvas_gallery_open {
                forget_rects(ui.ctx(), ["world.name", "komaphone.world.create"]);
            }
            opening_canvas_indicator(ui, &tokens);
        } else {
            empty_canvas_card(app, ui, false, &tokens);
        }
    }
}

fn opening_canvas_indicator(ui: &mut Ui, tokens: &Tokens) {
    let rect = ui.max_rect();
    let painter = ui.painter();
    let galley = painter.layout_no_wrap("Opening canvas…".to_owned(), FontId::proportional(13.0), tokens.text);
    let at = rect.min + vec2(14.0, 14.0);
    let backing = Rect::from_min_size(at, galley.size()).expand2(vec2(8.0, 4.0));
    painter.rect_filled(backing, 4.0, tokens.card);
    painter.rect_stroke(backing, 4.0, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    painter.galley(at, galley, tokens.text);
}

fn local_unavailable_card(ui: &mut Ui, tokens: &Tokens) {
    centered_card(ui, 420.0, 150.0, tokens, |ui, _| {
        ui.add(egui::Label::new(RichText::new("Local Canvases unavailable").size(17.0).strong().color(tokens.text)).wrap().selectable(false));
        ui.add(
            egui::Label::new(RichText::new("Local deep-zoom canvas storage requires the native desktop app.").color(tokens.text_dim)).wrap().selectable(false),
        );
    });
}

fn disconnected_card(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let primary_stroke = if tokens.bevel { tokens.field_border } else { tokens.primary_bg };
    centered_card(ui, 420.0, 176.0, tokens, |ui, inner_w| {
        ui.add(egui::Label::new(RichText::new("Sign in to open Shared Canvases").size(17.0).strong().color(tokens.text)).wrap().selectable(false));
        ui.add(
            egui::Label::new(
                RichText::new("Sign in with Google to create or collaborate on shared deep-zoom canvases. Solo Drawing remains available offline anytime.")
                    .color(tokens.text_dim),
            )
            .wrap()
            .selectable(false),
        );
        ui.add_space(4.0);
        let sign_in_resp = ui.add(
            egui::Button::new(RichText::new("Sign in with Google").color(tokens.primary_text).strong())
                .fill(tokens.primary_bg)
                .stroke(Stroke::new(1.0, primary_stroke))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .min_size(vec2(inner_w, 32.0)),
        );
        remember(ui, "world.disconnected.signIn", &sign_in_resp);
        if sign_in_resp.clicked() {
            open_sign_in_gate(app, Some(PostSignInTarget::SharedCanvases), None);
        }
        ui.add(
            egui::Label::new(RichText::new(format!("Komaphone v{}", env!("CARGO_PKG_VERSION"))).size(10.5).color(tokens.accessible_meta_on(tokens.card)))
                .selectable(false),
        );
    });
}

fn empty_canvas_card(app: &mut PhotocraftApp, ui: &mut Ui, is_local: bool, tokens: &Tokens) {
    let primary_stroke = if tokens.bevel { tokens.field_border } else { tokens.primary_bg };
    let visual_enabled = !app.ui.world.has_stranded_draft();
    let heading = if is_local { "Choose or create a Local Canvas" } else { "Choose or create a Shared Canvas" };
    let subtitle = if is_local {
        "Unlimited deep-zoom canvases saved directly on your PC — works offline anytime."
    } else {
        "Open an existing canvas, start a new one with friends, or accept an invitation."
    };
    centered_card(ui, 440.0, 210.0, tokens, |ui, inner_w| {
        ui.add(egui::Label::new(RichText::new(heading).size(17.0).strong().color(tokens.text)).wrap().selectable(false));
        ui.add(egui::Label::new(RichText::new(subtitle).color(tokens.text_dim)).wrap().selectable(false));
        ui.add_space(4.0);
        let (gallery_text, gallery_fill, gallery_border) = if visual_enabled {
            (RichText::new("Open Canvas Gallery").color(tokens.primary_text).strong(), tokens.primary_bg, primary_stroke)
        } else {
            (RichText::new("Open Canvas Gallery").color(tokens.text_dim), tokens.field, tokens.field_border)
        };
        let gallery_resp = ui.add_enabled(
            visual_enabled,
            egui::Button::new(gallery_text)
                .fill(gallery_fill)
                .stroke(Stroke::new(1.0, gallery_border))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .min_size(vec2(inner_w, 32.0)),
        );
        remember(ui, "world.empty.gallery", &gallery_resp);
        if gallery_resp.clicked() && !app.ui.world.unfinished() {
            app.ui.world.canvas_gallery_open = true;
        }
        ui.add_space(2.0);
        let mut submit_create = false;
        let ready = app.session.worlds.ready();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let btn_w = 104.0;
            let input_w = (inner_w - btn_w - 6.0).max(100.0);
            let input_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.world.name).desired_width(input_w).hint_text("New canvas name…"));
            if !app.ui.world.canvas_gallery_open {
                remember(ui, "world.name", &input_resp);
            }
            let has_name = !app.ui.world.name.trim().is_empty();
            if visual_enabled && ready && has_name && input_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                submit_create = true;
            }
            let can_create = visual_enabled && ready && has_name;
            let create_text_color = if can_create { tokens.text } else { tokens.text_dim };
            let disabled_tip =
                if !visual_enabled { "Finish or save your current stroke before creating a canvas" } else { "Enter a canvas name to enable Create" };
            let create_resp = ui
                .add_enabled(
                    can_create,
                    egui::Button::new(RichText::new("Create canvas").color(create_text_color))
                        .fill(tokens.field)
                        .stroke(Stroke::new(1.0, tokens.field_border))
                        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                        .min_size(vec2(btn_w, 26.0)),
                )
                .on_disabled_hover_text(disabled_tip);
            if !app.ui.world.canvas_gallery_open {
                remember(ui, "komaphone.world.create", &create_resp);
            }
            if create_resp.clicked() {
                submit_create = true;
            }
        });
        if submit_create && visual_enabled && ready && !app.ui.world.name.trim().is_empty() {
            create_canvas(app);
        }
        ui.add(
            egui::Label::new(RichText::new(format!("Komaphone v{}", env!("CARGO_PKG_VERSION"))).size(10.5).color(tokens.accessible_meta_on(tokens.card)))
                .selectable(false),
        );
    });
}

fn centered_card(ui: &mut Ui, max_w: f32, est_h: f32, tokens: &Tokens, body: impl FnOnce(&mut Ui, f32)) {
    let avail = ui.available_size();
    let card_w = (avail.x - 32.0).clamp(240.0, max_w);
    let inner_w = (card_w - 48.0).max(160.0);
    let top_pad = ((avail.y - est_h) * 0.42).max(20.0);
    let side_pad = ((avail.x - card_w) * 0.5).max(0.0);
    ui.add_space(top_pad);
    ui.horizontal(|ui| {
        ui.add_space(side_pad);
        ui.allocate_ui_with_layout(vec2(card_w, ui.available_height().max(1.0)), Layout::top_down(Align::Min), |ui| {
            Frame::NONE
                .fill(tokens.card)
                .stroke(Stroke::new(1.0, tokens.card_border))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 10.0;
                    body(ui, inner_w);
                });
        });
    });
}

fn create_canvas(app: &mut PhotocraftApp) {
    if app.ui.world.unfinished() {
        return;
    }
    let name = app.ui.world.name.trim().to_owned();
    if name.is_empty() {
        return;
    }
    app.ui.world.message = None;
    super::clear_world_notice(app);
    super::layers_panel::flush_pending_layer_edits_now(app);
    match app.run("komaphone.world.create", json!({"name": name})) {
        Ok(out) => {
            app.ui.world.pending_create_canvas = out.get("canvas").and_then(Value::as_str).and_then(|s| CanvasId::new(s).ok());
        }
        Err(err) => app.ui.world.message = Some(err),
    }
}

// ------------------------------------------------------------------ 5. Control Rect Cleanup

/// Clears tracked hit-rects and closes popovers for all Shared Canvas HUD controls when leaving the workspace.
pub(super) fn forget_hud_controls(ctx: &Context) {
    forget_canvas_controls(ctx);
    forget_rects(
        ctx,
        [
            "world.home",
            "world.canvasMenu",
            "world.activeName",
            "world.syncPill",
            "world.localStatus",
            "world.unseenBadge",
            "world.revision",
            "world.peers",
            "world.share",
            "world.peerLabels",
            "world.sync.retry",
            "world.sync.copyRetained",
            "world.toast",
            "world.toast.dismiss",
            "world.notice.dismiss",
            "world.disconnected.signIn",
            "world.empty.gallery",
            "world.name",
            "world.return",
            "world.invitePreview.join",
            "world.invitePreview.cancel",
            "komaphone.world.create",
            "komaphone.world.list",
        ],
    );
    Popup::close_id(ctx, Id::unique(SYNC_POPUP_ID));
    Popup::close_id(ctx, Id::unique(PEERS_POPUP_ID));
}

/// Clears tracked hit-rects for active-canvas controls when showing the disconnected or empty state.
pub(super) fn forget_canvas_controls(ctx: &Context) {
    forget_rects(ctx, ALL_TOOL_IDS.iter().copied());
    forget_rects(ctx, BRUSH_VALUE_IDS.iter().copied());
    forget_rects(ctx, STUDIO_BRUSH_ONLY_IDS.iter().copied());
    forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
    forget_line_controls(ctx);
    forget_shape_controls(ctx);
    forget_rects(ctx, TRANSPORT_IDS.iter().copied());
    forget_hud_layer_popover_controls(ctx);
    forget_rects(
        ctx,
        [
            "world.color",
            "world.color.bg",
            "world.color.swap",
            "komaphone.world.undo",
            "komaphone.world.redo",
            "world.hud.layer",
            "world.activeLayerBadge",
            "world.hud.bookmarks",
            "komaphone.world.home",
            "world.zoom",
            "world.dimensions",
            "world.sidebar.toggle",
            "world.dock.tab.draw",
            "world.dock.tab.world",
            "world.drawing",
            "world.review.scrub",
            "world.review.speed",
            "world.tour.scrub",
            "komaphone.world.review.markSeen",
        ],
    );
    Popup::close_id(ctx, Id::unique(HUD_LAYERS_POPUP_ID));
    Popup::close_id(ctx, Id::unique(HUD_BOOKMARKS_POPUP_ID));
    forget_review_speed_popover(ctx, true);
}

fn forget_line_controls(ctx: &Context) {
    forget_rects(ctx, LINE_BUTTON_IDS.iter().copied());
    forget_rects(ctx, LINE_STYLE_POPUP_IDS.iter().copied());
    forget_rects(ctx, LINE_ARROW_POPUP_IDS.iter().copied());
    Popup::close_id(ctx, Id::unique(LINE_STYLE_POPUP_ID));
    Popup::close_id(ctx, Id::unique(LINE_ARROWS_POPUP_ID));
}

fn forget_shape_controls(ctx: &Context) {
    forget_rects(ctx, SHAPE_OPTION_IDS.iter().copied());
    forget_rects(ctx, SHAPE_STYLE_POPUP_IDS.iter().copied());
    Popup::close_id(ctx, Id::unique(SHAPE_STYLE_POPUP_ID));
}

// ------------------------------------------------------------------ 6. State Snapshot Helpers

fn snapshot_active_hud(app: &PhotocraftApp) -> Option<HudSnapshot> {
    if !app.session.worlds.ready() {
        return None;
    }
    let active = app.session.worlds.active.as_ref()?;
    let transport = if let Some(interval) = active.viewer.review.as_ref().and_then(|r| r.interval.clone()) {
        Some(ActiveTransport::Review(interval))
    } else if let Some(playback) = app.session.worlds.tour_playback.clone() {
        let tour = active.display.tours.get(&playback.tour);
        let name = tour.map_or_else(|| "Tour".to_owned(), |t| t.name.clone());
        let duration_ms = tour.and_then(|t| t.duration_ms().ok()).unwrap_or(0);
        Some(ActiveTransport::Tour { name, playback, duration_ms })
    } else {
        app.session.worlds.flight.clone().map(ActiveTransport::Flight)
    };
    Some(HudSnapshot {
        active_layer: active.viewer.active_layer,
        hidden_mask: active.viewer.hidden_layers,
        layers: active.display.layers.to_vec(),
        layer_order: active.display.layer_order.to_vec(),
        bookmarks: active.viewer.bookmarks.clone(),
        scale_label: deep_canvas_scale_label(&active.viewer.camera),
        transport,
    })
}

fn unseen_change_count(app: &PhotocraftApp) -> u64 {
    if app.session.worlds.is_local() || !app.session.worlds.connected() {
        return 0;
    }
    let Some(active) = app.session.worlds.active.as_ref() else { return 0 };
    let Some(review) = active.viewer.review.as_ref() else { return 0 };
    if review.interval.is_some() {
        return 0;
    }
    active.canonical.unseen_change_count(review.reviewed_revision, review.viewer, app.ui.world.highlights.include_own)
}

fn collect_remote_peers(app: &PhotocraftApp) -> Vec<PeerEntry> {
    let Some(active) = app.session.worlds.active.as_ref() else { return Vec::new() };
    let canvas = active.info.canvas;
    let local_device = app.session.worlds.account.as_ref().map(|a| a.device);
    let mut out: Vec<PeerEntry> = Vec::new();
    for peer in &app.session.worlds.peers {
        if peer.camera.canvas != canvas || local_device == Some(peer.device) {
            continue;
        }
        if out.iter().any(|existing| existing.profile == peer.profile) {
            continue;
        }
        let name = panels::display_name(app, peer.profile).to_owned();
        let initial = name.chars().find(|c| c.is_alphanumeric()).or_else(|| name.chars().next()).map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect());
        out.push(PeerEntry { profile: peer.profile, name, initial, color: avatar_color(peer.profile) });
    }
    out
}

pub(super) fn avatar_color(profile: scene::OwnerId) -> Color32 {
    let mut hash: u32 = 2_166_136_261;
    for byte in profile.as_str().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    let idx = (hash as usize) % PEER_AVATAR_PALETTE.len();
    PEER_AVATAR_PALETTE.get(idx).copied().unwrap_or(Color32::from_rgb(0x2E, 0x5B, 0x88))
}

fn is_layer_hidden(mask: u8, layer_id: u8) -> bool {
    1u8.checked_shl(u32::from(layer_id)).is_some_and(|bit| (mask & bit) != 0)
}

pub(super) fn full_status_text(app: &PhotocraftApp) -> String {
    if app.ui.world.has_stranded_draft() {
        "Current stroke has not been saved".into()
    } else if app.ui.world.blender_active {
        "Blending · stroke in progress".into()
    } else if app.ui.world.is_drawing_draft() {
        if app.ui.world.is_erasing_draft() || app.ui.world.tool == WorldTool::Eraser {
            "Erasing · stroke in progress".into()
        } else {
            "Drawing · stroke in progress".into()
        }
    } else if app.ui.world.is_submitted_draft() {
        "Saving locally...".into()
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
    }
}

fn compute_sync_info(app: &PhotocraftApp, tokens: &Tokens) -> SyncInfo {
    let active = app.session.worlds.active.as_ref();
    let active_canvas = active.map(|a| a.info.canvas);
    let pending = active.map_or(0, |a| a.pending);
    let has_conflict = active_canvas.is_some_and(|c| app.session.worlds.recovery.iter().any(|r| r.operation.canvas == c && r.reason == "Conflict"));
    let server_ahead = active.is_some_and(|a| app.session.worlds.items.iter().any(|item| item.canvas == a.info.canvas && item.revision > a.info.revision));
    let full_status = full_status_text(app);
    let emerald = semantic_emerald(tokens);

    let (pill_label, dot_color) = if has_conflict {
        ("Conflict".to_owned(), tokens.warning)
    } else if app.ui.world.has_stranded_draft() {
        ("Unfinished".to_owned(), tokens.warning)
    } else if !app.session.worlds.connected() {
        ("Offline".to_owned(), tokens.text_dim)
    } else if let Some(ref err) = app.session.worlds.error {
        let label = if err.to_ascii_lowercase().contains("conflict") { "Conflict" } else { "Sync issue" };
        (label.to_owned(), tokens.warning)
    } else if app.session.worlds.worker_stopped() {
        ("Offline".to_owned(), tokens.warning)
    } else if app.ui.world.is_drawing_draft() || app.ui.world.blender_active || app.ui.world.is_submitted_draft() || app.session.worlds.has_pending_edits() {
        ("Saving...".to_owned(), tokens.accent)
    } else if pending > 0 {
        (format!("{pending} waiting"), tokens.accent)
    } else if server_ahead {
        ("Syncing...".to_owned(), tokens.accent)
    } else if active_canvas.is_some() {
        ("Synced".to_owned(), emerald)
    } else {
        ("Connected".to_owned(), emerald)
    };

    SyncInfo { pill_label, dot_color, full_status, pending, has_conflict, active_canvas }
}

pub(super) fn format_speed(speed: f64) -> String {
    if !speed.is_finite() || speed <= 0.0 {
        return "1x".into();
    }
    if speed >= 10.0 {
        return format!("{}x", speed.round() as u64);
    }
    let raw = format!("{speed:.2}");
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}x")
}

pub(super) fn format_duration_short(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0s".into();
    }
    if secs < 1.0 {
        return "<1s".into();
    }
    if secs < 59.5 {
        return format!("{}s", secs.round() as u64);
    }
    if secs < 3570.0 {
        let mins = secs / 60.0;
        if mins < 10.0 {
            let rounded = (mins * 10.0).round() / 10.0;
            if (rounded - rounded.round()).abs() < 0.05 {
                return format!("{}m", rounded.round() as u64);
            }
            return format!("{rounded:.1}m");
        }
        return format!("{}m", mins.round() as u64);
    }
    let hours = secs / 3600.0;
    if hours < 10.0 {
        let rounded = (hours * 10.0).round() / 10.0;
        if (rounded - rounded.round()).abs() < 0.05 {
            return format!("{}h", rounded.round() as u64);
        }
        return format!("{rounded:.1}h");
    }
    format!("{}h", hours.round() as u64)
}

fn forget_review_speed_popover(ctx: &Context, close: bool) {
    forget_rect(ctx, "world.transport.speed.slider");
    for preset in review::speed_presets_for_revisions(u64::MAX) {
        forget_rect(ctx, &format!("world.transport.speed.preset.{}", format_speed(preset)));
    }
    if close {
        Popup::close_id(ctx, Id::unique(HUD_REVIEW_SPEED_POPUP_ID));
    }
}

fn hud_review_speed_popover_body(app: &mut PhotocraftApp, ui: &mut Ui, interval: &Interval, idle: bool, tokens: &Tokens) {
    const POPOVER_W: f32 = HUD_REVIEW_SPEED_POPOVER_W;
    const SLIDER_W: f32 = 184.0;
    const VALUE_GAP: f32 = 6.0;
    const VALUE_W: f32 = POPOVER_W - SLIDER_W - VALUE_GAP;
    const COLS: usize = 3;
    const GAP: f32 = 4.0;
    let total = interval.total_revisions();
    let remaining = interval.remaining_revisions();
    let max_speed = review::max_speed_for_revisions(total).max(interval.speed).min(review::MAX_PLAYBACK_SPEED);
    let total_secs = review::estimated_duration_secs(total, interval.speed);
    let rem_secs = review::estimated_duration_secs(remaining, interval.speed);

    ui.set_width(POPOVER_W);
    ui.spacing_mut().item_spacing.y = 6.0;

    ui.horizontal(|ui| {
        ui.add(egui::Label::new(RichText::new("Playback speed").strong().size(11.5).color(tokens.text)).selectable(false));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let meta = if total == 0 {
                format_speed(interval.speed)
            } else if remaining > 0 && remaining < total {
                format!("~{} left", format_duration_short(rem_secs))
            } else {
                format!("~{} total", format_duration_short(total_secs))
            };
            ui.add(egui::Label::new(RichText::new(meta).font(theme::mono(10.5)).color(tokens.text_dim)).selectable(false));
        });
    });

    let mut speed = interval.speed.clamp(review::MIN_PLAYBACK_SPEED, max_speed);
    let mut changed = false;
    let slider_resp = ui
        .horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = VALUE_GAP;
            ui.spacing_mut().slider_width = SLIDER_W;
            let slider_resp = ui
                .add_enabled(idle, egui::Slider::new(&mut speed, review::MIN_PLAYBACK_SPEED..=max_speed).logarithmic(true).show_value(false))
                .on_hover_text("Adjust review playback speed");
            if slider_resp.changed() {
                changed = true;
            }
            let value_resp = ui
                .allocate_ui_with_layout(vec2(VALUE_W, CONTROL_HEIGHT), Layout::centered_and_justified(egui::Direction::LeftToRight), |ui| {
                    ui.spacing_mut().button_padding.x = 6.0;
                    ui.add_enabled(
                        idle,
                        egui::DragValue::new(&mut speed)
                            .range(review::MIN_PLAYBACK_SPEED..=max_speed)
                            .speed((interval.speed * 0.02).max(0.05))
                            .min_size(vec2(VALUE_W, CONTROL_HEIGHT))
                            .clip_text(true)
                            .custom_formatter(|v, _| format_speed(v))
                            .custom_parser(|s| s.trim().trim_end_matches(['x', 'X']).parse::<f64>().ok()),
                    )
                    .on_hover_text("Drag or click to type playback speed")
                })
                .inner;
            if value_resp.changed() {
                changed = true;
            }
            slider_resp
        })
        .inner;
    remember(ui, "world.transport.speed.slider", &slider_resp);
    if changed && idle {
        run(app, "komaphone.world.review.control", json!({"state": if interval.playing { "play" } else { "pause" }, "speed": speed}));
    }

    widgets::hairline(ui);

    let presets = review::speed_presets_for_revisions(total);
    let chip_w = ((POPOVER_W - GAP * (COLS as f32 - 1.0)) / COLS as f32).floor();
    let mut chosen: Option<f64> = None;
    for row in presets.chunks(COLS) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for &preset in row {
                let spd = format_speed(preset);
                let dur = if total > 0 { Some(format_duration_short(review::estimated_duration_secs(total, preset))) } else { None };
                let label = match &dur {
                    Some(d) => format!("{spd} · {d}"),
                    None => spd.clone(),
                };
                let selected = (interval.speed - preset).abs() / preset.max(review::MIN_PLAYBACK_SPEED) < 0.02;
                let resp = paint_fixed_pill_button(ui, &label, chip_w, selected, idle, tokens);
                let tip = match &dur {
                    Some(d) => format!("Set speed to {spd} (~{d} for {total} revisions)"),
                    None => format!("Set speed to {spd}"),
                };
                let resp = attach_tooltip(resp, &tip, idle);
                remember(ui, &format!("world.transport.speed.preset.{spd}"), &resp);
                if resp.clicked() && idle {
                    chosen = Some(preset);
                }
            }
        });
    }
    // Clear any higher preset rects that are not shown for this smaller interval.
    for preset in review::speed_presets_for_revisions(u64::MAX) {
        if preset > max_speed {
            forget_rect(ui.ctx(), &format!("world.transport.speed.preset.{}", format_speed(preset)));
        }
    }
    if let Some(next) = chosen {
        run(app, "komaphone.world.review.control", json!({"state": if interval.playing { "play" } else { "pause" }, "speed": next}));
    }
}

fn paint_fixed_pill_button(ui: &mut Ui, label: &str, width: f32, selected: bool, enabled: bool, tokens: &Tokens) -> Response {
    let enabled = enabled && ui.is_enabled();
    let font = FontId::proportional(10.5);
    let galley = crate::tab_strip::elided(ui, label, font, tokens.text, (width - 8.0).max(16.0));
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), sense);
    if ui.is_rect_visible(rect) {
        let (fill, border, text_color) = if !enabled {
            (tokens.field, tokens.card_border, tokens.text_faint)
        } else if selected {
            (tokens.primary_bg, tokens.accent_border, tokens.primary_text)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, tokens.field_border, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, tokens.text)
        } else {
            (tokens.field, tokens.field_border, tokens.text)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley_with_override_text_color(rect.center() - galley.size() * 0.5, galley, text_color);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    resp
}

fn mark_obscured(app: &mut PhotocraftApp, rect: Rect) {
    #[cfg(not(target_arch = "wasm32"))]
    app.world_probe.obscured(rect);
    #[cfg(target_arch = "wasm32")]
    let _ = (app, rect);
}

// ------------------------------------------------------------------ 7. Shared Matte Primitives

fn floating_pill_area<R>(
    app: &mut PhotocraftApp,
    ctx: &Context,
    anchor: PillAnchor,
    add_contents: impl FnOnce(&mut PhotocraftApp, &mut Ui, &Tokens) -> R,
) -> (Rect, R) {
    let tokens = Tokens::get(ctx);
    let disable = app.ui.world.close_prompt;
    let frame = Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(anchor.margin);
    let safe_bounds = if anchor.bounds.is_positive() { anchor.bounds } else { ctx.content_rect() };
    let resp = Area::new(Id::unique(anchor.id))
        .fade_in(false)
        .order(Order::Middle)
        .pivot(anchor.pivot)
        .fixed_pos(anchor.pos)
        .movable(false)
        .sense(Sense::click())
        .constrain_to(safe_bounds)
        .show(ctx, |ui| {
            if disable {
                ui.disable();
            }
            frame.show(ui, |ui| add_contents(app, ui, &tokens)).inner
        });
    mark_obscured(app, resp.response.rect);
    (resp.response.rect, resp.inner)
}

fn popup_frame(ui: &Ui, margin: Margin, tokens: &Tokens) -> Frame {
    Frame::popup(ui.style())
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(margin)
}

fn paint_static_status_chip(ui: &mut Ui, label: &str, dot_color: Color32, clickable: bool, tokens: &Tokens) -> Response {
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let pad_x = 8.0_f32;
    let dot_w = 7.0_f32;
    let gap = 5.0_f32;
    let width = pad_x * 2.0 + dot_w + gap + galley.size().x;
    let sense = if clickable && ui.is_enabled() { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 22.0), sense);
    if ui.is_rect_visible(rect) {
        let fill = if clickable && resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if clickable && resp.hovered() {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if clickable && resp.hovered() { tokens.accent_border } else { tokens.card_border };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().circle_filled(pos2(rect.left() + pad_x + 3.0, rect.center().y), 3.0, dot_color);
        ui.painter().galley(pos2(rect.left() + pad_x + dot_w + gap, rect.center().y - galley.size().y * 0.5), galley, tokens.text);
    }
    resp
}

fn paint_status_chip(ui: &mut Ui, label: &str, dot_color: Color32, open: bool, tokens: &Tokens) -> Response {
    let enabled = ui.is_enabled();
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let pad_x = 8.0_f32;
    let dot_w = 7.0_f32;
    let gap = 5.0_f32;
    let width = pad_x * 2.0 + dot_w + gap + galley.size().x;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 22.0), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let fill = if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() || open {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if open || resp.hovered() { tokens.accent_border } else { tokens.card_border };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().circle_filled(pos2(rect.left() + pad_x + 3.0, rect.center().y), 3.0, dot_color);
        ui.painter().galley(pos2(rect.left() + pad_x + dot_w + gap, rect.center().y - galley.size().y * 0.5), galley, tokens.text);
    }
    resp
}

fn paint_accent_badge(ui: &mut Ui, label: &str, enabled: bool, tokens: &Tokens) -> Response {
    let font = theme::semibold(11.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 14.0, 22.0), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let (fill, ink) = if !enabled {
            (tokens.field, tokens.text_faint)
        } else if resp.hovered() {
            let hover_ink = if theme::contrast_ratio(tokens.text, tokens.hover) >= 4.5 { tokens.text } else { tokens.accent_text };
            (tokens.hover, hover_ink)
        } else {
            (tokens.accent_soft, tokens.accent_soft_text_pair(tokens.chrome).0)
        };
        let border = if enabled { tokens.accent_border } else { tokens.card_border };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley_with_override_text_color(rect.center() - galley.size() * 0.5, galley, ink);
    }
    resp
}

fn paint_primary_pill(ui: &mut Ui, label: &str, enabled: bool, tokens: &Tokens) -> Response {
    let enabled = enabled && ui.is_enabled();
    let font = theme::semibold(11.5);
    let ink = if enabled { tokens.primary_text } else { tokens.text_dim };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, ink);
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 18.0, CONTROL_HEIGHT), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let (fill, border) = if !enabled {
            (tokens.field, tokens.field_border)
        } else if resp.is_pointer_button_down_on() {
            (tokens.primary_bg.gamma_multiply(0.85), tokens.accent_border)
        } else if resp.hovered() {
            (tokens.primary_bg.gamma_multiply(0.93), tokens.accent_border)
        } else {
            (tokens.primary_bg, if tokens.bevel { tokens.field_border } else { tokens.accent_border })
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley_with_override_text_color(rect.center() - galley.size() * 0.5, galley, ink);
    }
    resp
}

fn paint_pill_button(ui: &mut Ui, label: &str, selected: bool, enabled: bool, tokens: &Tokens) -> Response {
    let enabled = enabled && ui.is_enabled();
    let font = FontId::proportional(11.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 12.0, CONTROL_HEIGHT), sense);
    if ui.is_rect_visible(rect) {
        let (fill, border, text_color) = if !enabled {
            (tokens.field, tokens.card_border, tokens.text_faint)
        } else if selected {
            (tokens.primary_bg, tokens.accent_border, tokens.primary_text)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, tokens.field_border, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, tokens.text)
        } else {
            (tokens.field, tokens.field_border, tokens.text)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley_with_override_text_color(rect.center() - galley.size() * 0.5, galley, text_color);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    resp
}

/// Case-insensitive, trimmed canvas-name comparison for active-catalog duplicate detection.
fn canvas_names_match(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.is_ascii() && b.is_ascii() { a.eq_ignore_ascii_case(b) } else { a.to_lowercase() == b.to_lowercase() }
}

/// True when another canvas in the active catalog shares `active_name` (trimmed, case-insensitive).
fn has_duplicate_canvas_name(items: &[photocraft_engine::scene::world_protocol::CanvasSummary], active_canvas: CanvasId, active_name: &str) -> bool {
    if active_name.trim().is_empty() {
        return false;
    }
    items.iter().any(|item| item.canvas != active_canvas && canvas_names_match(&item.name, active_name))
}

/// Returns `(active_folder_name, disambiguate_prefix)` for the active canvas in the active mode.
///
/// `disambiguate_prefix` is populated ONLY when the active canvas belongs to a folder under
/// `active_account()` AND another canvas in the active catalog shares its name.
fn resolve_active_canvas_folder(app: &PhotocraftApp) -> (Option<String>, Option<String>) {
    if !app.session.worlds.ready() {
        return (None, None);
    }
    let Some((acct, active)) = app.session.worlds.active_account().zip(app.session.worlds.active.as_ref()) else {
        return (None, None);
    };
    let Some(folder) = app.ui.world.folders.folder_for_canvas(acct.profile, active.info.canvas) else {
        return (None, None);
    };
    let folder_name = folder.name.trim();
    if folder_name.is_empty() {
        return (None, None);
    }
    let folder_owned = folder_name.to_owned();
    let prefix = has_duplicate_canvas_name(&app.session.worlds.items, active.info.canvas, &active.info.name).then(|| folder_owned.clone());
    (Some(folder_owned), prefix)
}

/// Splits `text_max` between `(folder_budget, name_budget, truncated)` around a separator of width
/// `sep_w` so both folder prefix and canvas title remain legible inside compact header budgets.
fn split_disambiguated_widths(text_max: f32, sep_w: f32, folder_nat: f32, name_nat: f32) -> (f32, f32, bool) {
    let text_max = if text_max.is_finite() { text_max.max(16.0) } else { 16.0 };
    let sep_w = if sep_w.is_finite() { sep_w.max(0.0) } else { 0.0 };
    let folder_nat = if folder_nat.is_finite() { folder_nat.max(0.0) } else { 0.0 };
    let name_nat = if name_nat.is_finite() { name_nat.max(0.0) } else { 0.0 };
    if folder_nat + sep_w + name_nat <= text_max {
        return (folder_nat, name_nat, false);
    }
    let avail = (text_max - sep_w).max(8.0);
    let min_part = (avail * 0.35).min(36.0);
    if name_nat <= avail - min_part {
        (avail - name_nat, name_nat, true)
    } else if folder_nat <= (avail * 0.42).max(min_part) {
        (folder_nat, (avail - folder_nat).max(min_part), true)
    } else {
        let folder_w = (avail * 0.40).floor().max(min_part);
        (folder_w, (avail - folder_w).max(1.0), true)
    }
}

fn paint_prefixed_dropdown_pill(ui: &mut Ui, prefix: &str, label: &str, spec: DropdownSpec<'_>, tokens: &Tokens) -> Response {
    const SEP: &str = " / ";
    let pad_x = 7.0_f32;
    let chevron_w = 11.0_f32;
    let text_max = (spec.max_width - pad_x * 2.0 - chevron_w).max(16.0);
    let enabled = spec.enabled && ui.is_enabled();
    let ink = if enabled { spec.text_color } else { tokens.text_faint };
    let font = FontId::proportional(11.5);

    let folder_nat_galley = ui.painter().layout_no_wrap(prefix.to_owned(), font.clone(), ink);
    let sep_galley = ui.painter().layout_no_wrap(SEP.to_owned(), font.clone(), ink);
    let name_nat_galley = ui.painter().layout_no_wrap(label.to_owned(), font.clone(), ink);

    let (folder_budget, _name_budget, truncated) =
        split_disambiguated_widths(text_max, sep_galley.size().x, folder_nat_galley.size().x, name_nat_galley.size().x);

    let (folder_galley, name_galley) = if truncated {
        let fg = if folder_nat_galley.size().x > folder_budget + 0.5 {
            crate::tab_strip::elided(ui, prefix, font.clone(), ink, folder_budget)
        } else {
            folder_nat_galley
        };
        let rem_for_name = (text_max - fg.size().x - sep_galley.size().x).max(8.0);
        let ng =
            if name_nat_galley.size().x > rem_for_name + 0.5 { crate::tab_strip::elided(ui, label, font.clone(), ink, rem_for_name) } else { name_nat_galley };
        (fg, ng)
    } else {
        (folder_nat_galley, name_nat_galley)
    };

    let content_w = (folder_galley.size().x + sep_galley.size().x + name_galley.size().x).min(text_max);
    let width = (pad_x * 2.0 + content_w + chevron_w).min(spec.max_width);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            tokens.field
        } else if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() || spec.active {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if spec.active || resp.has_focus() { tokens.accent_border } else { tokens.field_border };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);

        let prefix_ink = if enabled { tokens.accessible_meta_on(fill) } else { tokens.text_faint };
        let text_clip =
            Rect::from_min_max(pos2(rect.left() + pad_x, rect.top()), pos2((rect.right() - pad_x - chevron_w + 1.0).max(rect.left() + pad_x), rect.bottom()))
                .intersect(ui.clip_rect());
        let text_painter = ui.painter().with_clip_rect(text_clip);

        if !truncated {
            let mut job = egui::text::LayoutJob::default();
            job.append(prefix, 0.0, egui::TextFormat::simple(font.clone(), prefix_ink));
            job.append(SEP, 0.0, egui::TextFormat::simple(font.clone(), prefix_ink));
            job.append(label, 0.0, egui::TextFormat::simple(font, ink));
            let combined = text_painter.layout_job(job);
            text_painter.galley(pos2(rect.left() + pad_x, rect.center().y - combined.size().y * 0.5), combined, ink);
        } else {
            let mut x = rect.left() + pad_x;
            let fy = rect.center().y - folder_galley.size().y * 0.5;
            let fw = folder_galley.size().x;
            text_painter.galley_with_override_text_color(pos2(x, fy), folder_galley, prefix_ink);
            x += fw;
            let sy = rect.center().y - sep_galley.size().y * 0.5;
            let sw = sep_galley.size().x;
            text_painter.galley_with_override_text_color(pos2(x, sy), sep_galley, prefix_ink);
            x += sw;
            let ny = rect.center().y - name_galley.size().y * 0.5;
            text_painter.galley_with_override_text_color(pos2(x, ny), name_galley, ink);
        }

        let chevron_rect = Rect::from_min_size(pos2(rect.right() - pad_x - 7.0, rect.top()), vec2(7.0, rect.height()));
        let visuals = if enabled { ui.style().interact(&resp) } else { &ui.style().visuals.widgets.noninteractive };
        widgets::chevron_icon(ui, chevron_rect, visuals, false);
    }
    resp
}

fn paint_dropdown_pill(ui: &mut Ui, spec: DropdownSpec<'_>, tokens: &Tokens) -> Response {
    let pad_x = 7.0_f32;
    let icon_extra = if spec.icon.is_some() { 16.0 } else { 0.0 };
    let chevron_w = 11.0_f32;
    let text_max = (spec.max_width - pad_x * 2.0 - icon_extra - chevron_w).max(16.0);
    let enabled = spec.enabled && ui.is_enabled();
    let ink = if enabled { spec.text_color } else { tokens.text_faint };
    let galley = crate::tab_strip::elided(ui, spec.label, FontId::proportional(11.5), ink, text_max);
    let width = (pad_x * 2.0 + icon_extra + galley.size().x + chevron_w).min(spec.max_width);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            tokens.field
        } else if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() || spec.active {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if spec.active || resp.has_focus() { tokens.accent_border } else { tokens.field_border };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let mut cursor_x = rect.left() + pad_x;
        if let Some(icon_name) = spec.icon {
            let icon_rect = Rect::from_min_size(pos2(cursor_x, rect.top()), vec2(12.0, rect.height()));
            icons::paint(ui, icon_rect, icon_name, 12.0, ink);
            cursor_x += icon_extra;
        }
        ui.painter().galley(pos2(cursor_x, rect.center().y - galley.size().y * 0.5), galley, ink);
        let chevron_rect = Rect::from_min_size(pos2(rect.right() - pad_x - 7.0, rect.top()), vec2(7.0, rect.height()));
        let visuals = if enabled { ui.style().interact(&resp) } else { &ui.style().visuals.widgets.noninteractive };
        widgets::chevron_icon(ui, chevron_rect, visuals, false);
    }
    resp
}

fn paint_icon_button(ui: &mut Ui, size: Vec2, icon_name: &str, icon_size: f32, state: ButtonState, tokens: &Tokens) -> Response {
    let selected = state.selected;
    let enabled = state.enabled && ui.is_enabled();
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let (fill, stroke, tint) = if !enabled {
            (Color32::TRANSPARENT, Stroke::NONE, tokens.text_faint)
        } else if selected {
            (tokens.primary_bg, Stroke::new(1.0, tokens.accent_border), tokens.primary_text)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, Stroke::new(1.0, tokens.field_border), tokens.text)
        } else if resp.hovered() {
            (tokens.hover, Stroke::new(1.0, tokens.field_border), tokens.text)
        } else {
            (Color32::TRANSPARENT, Stroke::NONE, tokens.icon)
        };
        if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
            ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, stroke, StrokeKind::Inside);
        }
        if resp.has_focus() && enabled {
            ui.painter().rect_stroke(rect, CornerRadius::same(CONTROL_RADIUS), Stroke::new(1.0, tokens.accent), StrokeKind::Outside);
        }
        icons::paint(ui, rect, icon_name, icon_size, tint);
    }
    resp
}

fn paint_horizontal_slider(ui: &mut Ui, id: Id, width: f32, value: &mut f32, spec: SliderSpec, tokens: &Tokens) -> Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width.max(36.0), 18.0), Sense::hover());
    let mut resp = ui.interact(rect, id, if spec.enabled { Sense::click_and_drag() } else { Sense::hover() });
    let track = Rect::from_center_size(rect.center(), vec2((rect.width() - 10.0).max(8.0), 5.0));
    let (lo, hi) = (spec.min, spec.max);

    if spec.enabled
        && (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
        && track.width() > 0.0
        && hi > lo
    {
        let frac = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
        let next = curve_value(frac, lo, hi, spec.curve);
        if (next - *value).abs() > f32::EPSILON {
            *value = next;
            resp.mark_changed();
        }
    }
    apply_slider_gestures(ui, &mut resp, value, spec);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let frac = curve_fraction(*value, lo, hi, spec.curve);
        let knob_x = track.left() + frac * track.width();
        p.rect(track, CornerRadius::same(2), tokens.field, Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
        let filled = Rect::from_min_max(track.min, pos2(knob_x, track.bottom()));
        if filled.width() > 0.5 {
            p.rect_filled(filled, CornerRadius::same(2), if spec.enabled { tokens.accent } else { tokens.text_faint });
        }
        let thumb = Rect::from_center_size(pos2(knob_x, rect.center().y), vec2(8.0, 14.0));
        let thumb_fill = if !spec.enabled {
            tokens.field_border
        } else if resp.dragged() || resp.hovered() {
            tokens.text
        } else {
            tokens.text.gamma_multiply(0.92)
        };
        p.rect(thumb, CornerRadius::same(2), thumb_fill, Stroke::new(1.0, tokens.chrome), StrokeKind::Outside);
    }
    resp.widget_info(|| egui::WidgetInfo::slider(spec.enabled, f64::from(*value), spec.label));
    resp
}

fn apply_slider_gestures(ui: &Ui, resp: &mut Response, value: &mut f32, spec: SliderSpec) {
    let (lo, hi) = (spec.min, spec.max);
    if !spec.enabled || hi <= lo {
        return;
    }
    if let Some(reset) = spec.reset
        && widgets::second_click(ui, resp)
    {
        let clamped = reset.clamp(lo, hi);
        if (clamped - *value).abs() > f32::EPSILON {
            *value = clamped;
            resp.mark_changed();
        }
    }
    if let Some(step) = spec.wheel_step {
        let notches = widgets::wheel_notches_of(ui, resp.id, resp.hovered(), 10.0);
        if notches != 0.0 {
            let next = (*value + notches * step).clamp(lo, hi);
            if next.is_finite() && (next - *value).abs() > f32::EPSILON {
                *value = next;
                resp.mark_changed();
            }
        }
    }
}

fn curve_value(fraction: f32, lo: f32, hi: f32, curve: Option<f32>) -> f32 {
    let f = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 };
    match curve {
        Some(k) if k.is_finite() && k > 0.0 => lo + f.powf(k) * (hi - lo),
        _ => lo + f * (hi - lo),
    }
}

fn curve_fraction(value: f32, lo: f32, hi: f32, curve: Option<f32>) -> f32 {
    if !value.is_finite() || hi <= lo {
        return 0.0;
    }
    let f = ((value - lo) / (hi - lo)).clamp(0.0, 1.0);
    match curve {
        Some(k) if k.is_finite() && k > 0.0 => f.powf(1.0 / k),
        _ => f,
    }
}

fn attach_tooltip(resp: Response, tip: &str, enabled: bool) -> Response {
    let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    resp.on_hover_text(tip).on_disabled_hover_text(tip)
}

fn paint_vertical_panel_edge(ui: &Ui, margin: Margin, right_edge: bool, color: Color32) {
    let inner = ui.max_rect();
    let outer = Rect::from_min_max(
        pos2(inner.left() - f32::from(margin.left), inner.top() - f32::from(margin.top)),
        pos2(inner.right() + f32::from(margin.right), inner.bottom() + f32::from(margin.bottom)),
    );
    let x = if right_edge { outer.right() - 0.5 } else { outer.left() + 0.5 };
    ui.painter().with_clip_rect(outer.intersect(ui.ctx().content_rect())).vline(x, outer.y_range(), Stroke::new(1.0, color));
}

fn paint_bottom_panel_edge(ui: &Ui, margin: Margin, color: Color32) {
    let inner = ui.max_rect();
    let outer = Rect::from_min_max(
        pos2(inner.left() - f32::from(margin.left), inner.top() - f32::from(margin.top)),
        pos2(inner.right() + f32::from(margin.right), inner.bottom() + f32::from(margin.bottom)),
    );
    ui.painter().with_clip_rect(outer.intersect(ui.ctx().content_rect())).hline(outer.x_range(), outer.bottom() - 0.5, Stroke::new(1.0, color));
}

fn rgba_to_color32(c: [f32; 4]) -> Color32 {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    Color32::from_rgb(byte(c[0]), byte(c[1]), byte(c[2]))
}

#[cfg(test)]
mod tests {
    use super::{PEER_AVATAR_PALETTE, canvas_names_match, has_duplicate_canvas_name, resolve_active_canvas_folder, split_disambiguated_widths, top_bar};
    use crate::komaphone_workspace;
    use crate::theme::ThemeKind;
    use crate::{PhotocraftApp, Services};
    use egui::{Color32, Pos2, Rect, Vec2, vec2};
    use photocraft_engine::Session;
    use photocraft_engine::scene::{
        CanvasId, OwnerId, coordinates,
        shared::{DeviceId as WorldDeviceId, WorldState},
        world_protocol::CanvasSummary,
    };
    use photocraft_engine::worlds::{Account, Canvas, Viewer, WorldMode};
    use std::sync::Arc;

    fn owner(n: u128) -> OwnerId {
        OwnerId::new(&format!("{n:032x}")).unwrap()
    }

    fn device(n: u128) -> WorldDeviceId {
        WorldDeviceId::new(&format!("{n:032x}")).unwrap()
    }

    fn canvas_id(n: u128) -> CanvasId {
        CanvasId::new(&format!("{n:032x}")).unwrap()
    }

    fn summary(canvas: CanvasId, owner_id: OwnerId, name: &str) -> CanvasSummary {
        CanvasSummary {
            canvas,
            owner: owner_id,
            name: name.into(),
            initial_name: name.into(),
            revision: 7,
            epoch: 1,
            updated_ms: 1_795_200_000_000,
            import_origin: None,
        }
    }

    fn make_active_canvas(info: CanvasSummary) -> Canvas {
        let world = Arc::new(WorldState::new(info.canvas, info.owner, info.name.clone()).unwrap());
        Canvas {
            viewer: Viewer { camera: coordinates::home(info.canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            info,
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            notice: None,
        }
    }

    fn paint_top_bar(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2) -> Vec<(String, Rect)> {
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), ..Default::default() }, |ui| {
            top_bar(app, ui);
        });
        let mut texts = Vec::new();
        fn visit(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(t) => {
                    let r = t.visual_bounding_rect().intersect(clip);
                    if r.is_positive() {
                        out.push((t.galley.text().to_owned(), r));
                    }
                }
                egui::Shape::Vec(list) => {
                    for s in list {
                        visit(s, clip, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            visit(&clipped.shape, clipped.clip_rect, &mut texts);
        }
        out.textures_delta.clear();
        texts
    }

    fn pill_texts(texts: &[(String, Rect)], pill: Rect) -> Vec<String> {
        let expanded = pill.expand(1.0);
        texts.iter().filter(|(_, r)| expanded.intersects(*r)).map(|(t, _)| t.clone()).collect()
    }

    #[test]
    fn peer_avatar_palette_meets_wcag_aa_against_white() {
        assert_eq!(PEER_AVATAR_PALETTE.len(), 6);
        for (idx, color) in PEER_AVATAR_PALETTE.into_iter().enumerate() {
            let ratio = crate::theme::contrast_ratio(color, Color32::WHITE);
            assert!(ratio >= 4.5, "PEER_AVATAR_PALETTE[{idx}] {color:?} contrast {ratio:.2} < 4.5 against white");
        }
    }

    #[test]
    fn canvas_name_duplicate_detection_is_trimmed_and_case_insensitive() {
        let o = owner(1);
        let c1 = canvas_id(1);
        let c2 = canvas_id(2);
        let c3 = canvas_id(3);

        assert!(canvas_names_match("12/28/26", "12/28/26"));
        assert!(canvas_names_match("  12/28/26 ", "12/28/26"));
        assert!(canvas_names_match("Sketchbook", "sketchbook"));
        assert!(canvas_names_match("Été", "été"));
        assert!(!canvas_names_match("   ", "   "));
        assert!(!canvas_names_match("", "12/28/26"));
        assert!(!canvas_names_match("Alpha", "Beta"));

        let items = vec![summary(c1, o, "12/28/26"), summary(c2, o, "  12/28/26  "), summary(c3, o, "Unique Mural")];
        assert!(has_duplicate_canvas_name(&items, c1, "12/28/26"));
        assert!(has_duplicate_canvas_name(&items, c2, "12/28/26"));
        assert!(!has_duplicate_canvas_name(&items, c3, "Unique Mural"), "unrelated duplicate pair must not trigger for unique active canvas");
        assert!(!has_duplicate_canvas_name(&[summary(c1, o, "12/28/26")], c1, "12/28/26"), "canvas must never duplicate itself");
        assert!(!has_duplicate_canvas_name(&items, c1, "   "));
    }

    #[test]
    fn split_disambiguated_widths_respects_budget_and_handles_edge_cases() {
        let (fw, nw, truncated) = split_disambiguated_widths(139.0, 10.0, 40.0, 50.0);
        assert!(!truncated);
        assert_eq!((fw, nw), (40.0, 50.0));

        // Long folder + short name keeps full canvas name intact.
        let (fw, nw, truncated) = split_disambiguated_widths(139.0, 10.0, 180.0, 48.0);
        assert!(truncated);
        assert!((nw - 48.0).abs() < 0.01);
        assert!(fw + 10.0 + nw <= 139.0 + 0.01);

        // Short folder + long name keeps full folder intact.
        let (fw, nw, truncated) = split_disambiguated_widths(139.0, 10.0, 38.0, 180.0);
        assert!(truncated);
        assert!((fw - 38.0).abs() < 0.01);
        assert!(fw + 10.0 + nw <= 139.0 + 0.01);

        // Both long stay strictly within budget.
        let (fw, nw, truncated) = split_disambiguated_widths(139.0, 10.0, 200.0, 200.0);
        assert!(truncated);
        assert!(fw + 10.0 + nw <= 139.0 + 0.01);

        // Adversarial NaN / negative inputs remain finite and non-panicking.
        let (fw, nw, _) = split_disambiguated_widths(f32::NAN, f32::INFINITY, -10.0, f32::NAN);
        assert!(fw.is_finite() && nw.is_finite());
    }

    #[test]
    fn active_header_pill_disambiguates_duplicates_only_and_isolates_shared_and_local_modes() {
        let size = vec2(1280.0, 720.0);
        let shared_owner = owner(0x1001);
        let shared_dev = device(0x2001);
        let local_owner = owner(0x9001);
        let local_dev = device(0x9002);

        let c_comics = canvas_id(0xA1);
        let c_dnd = canvas_id(0xA2);
        let c_unfiled = canvas_id(0xA3);
        let c_unique = canvas_id(0xA4);
        let c_long = canvas_id(0xA5);

        for theme in [ThemeKind::ProMedium, ThemeKind::ProLight] {
            let mut app = PhotocraftApp::new(Session::new(), Services::default());
            app.ui.komaphone.enabled = true;
            app.custom_titlebar = true;
            app.ui.theme = theme;
            app.session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: shared_owner, device: shared_dev });
            app.session.worlds.local_account = Some(Account { endpoint: "local".into(), profile: local_owner, device: local_dev });

            let f_comics = app.ui.world.folders.create_folder(shared_owner, "Comics").unwrap();
            let f_dnd = app.ui.world.folders.create_folder(shared_owner, "D&D Maps").unwrap();
            let f_long = app.ui.world.folders.create_folder(shared_owner, "Very Long Collaborative Studies").unwrap();
            let f_local_secret = app.ui.world.folders.create_folder(local_owner, "Local Private").unwrap();

            let shared_items = vec![
                summary(c_comics, shared_owner, "12/28/26"),
                summary(c_dnd, shared_owner, "  12/28/26 "),
                summary(c_unfiled, shared_owner, "12/28/26"),
                summary(c_unique, shared_owner, "Unique Sunset"),
                summary(c_long, shared_owner, "12/28/26"),
            ];
            let live_ids: Vec<CanvasId> = shared_items.iter().map(|i| i.canvas).collect();
            app.ui.world.folders.assign_canvas(shared_owner, c_comics, Some(&f_comics.id), &live_ids).unwrap();
            app.ui.world.folders.assign_canvas(shared_owner, c_dnd, Some(&f_dnd.id), &live_ids).unwrap();
            app.ui.world.folders.assign_canvas(shared_owner, c_unique, Some(&f_comics.id), &live_ids).unwrap();
            app.ui.world.folders.assign_canvas(shared_owner, c_long, Some(&f_long.id), &live_ids).unwrap();
            // Assign c_unfiled ONLY in Local folder store to prove Shared mode never reads Local folders.
            app.ui.world.folders.assign_canvas(local_owner, c_unfiled, Some(&f_local_secret.id), &live_ids).unwrap();

            app.session.worlds.mode = WorldMode::Shared;
            app.session.worlds.items = shared_items.clone();

            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, theme);

            // 1. Unique filed canvas -> plain name (no folder prefix).
            app.session.worlds.active = Some(make_active_canvas(shared_items[3].clone()));
            assert_eq!(resolve_active_canvas_folder(&app), (Some("Comics".into()), None));
            let _ = paint_top_bar(&mut app, &ctx, size);
            let texts = paint_top_bar(&mut app, &ctx, size);
            let pill = komaphone_workspace::control_rect(&ctx, "world.canvasMenu").expect("pill");
            let inside = pill_texts(&texts, pill);
            assert!(inside.iter().any(|t| t == "Unique Sunset"), "{theme:?}: expected plain title, got {inside:?}");
            assert!(!inside.iter().any(|t| t.contains("Comics")), "{theme:?}: unique canvas must not show folder prefix: {inside:?}");

            // 2. Duplicate filed canvas -> compact "folder / name".
            app.session.worlds.active = Some(make_active_canvas(shared_items[0].clone()));
            assert_eq!(resolve_active_canvas_folder(&app), (Some("Comics".into()), Some("Comics".into())));
            let _ = paint_top_bar(&mut app, &ctx, size);
            let texts = paint_top_bar(&mut app, &ctx, size);
            let pill = komaphone_workspace::control_rect(&ctx, "world.canvasMenu").expect("pill");
            let inside = pill_texts(&texts, pill);
            assert!(inside.iter().any(|t| t == "Comics / 12/28/26"), "{theme:?}: expected disambiguated prefix, got {inside:?}");

            // 3. Unfiled duplicate canvas -> plain name (and never leaks Local folder for same CanvasId).
            app.session.worlds.active = Some(make_active_canvas(shared_items[2].clone()));
            assert_eq!(resolve_active_canvas_folder(&app), (None, None));
            let _ = paint_top_bar(&mut app, &ctx, size);
            let texts = paint_top_bar(&mut app, &ctx, size);
            let pill = komaphone_workspace::control_rect(&ctx, "world.canvasMenu").expect("pill");
            let inside = pill_texts(&texts, pill);
            assert!(inside.iter().any(|t| t == "12/28/26"), "{theme:?}: expected plain unfiled title, got {inside:?}");
            assert!(!inside.iter().any(|t| t.contains(" / ") || t.contains("Local Private")), "{theme:?}: unexpected prefix: {inside:?}");

            // 4. Long folder + duplicate name -> truncates inside compact 164px budget with zero overlap.
            app.session.worlds.active = Some(make_active_canvas(shared_items[4].clone()));
            assert_eq!(resolve_active_canvas_folder(&app), (Some("Very Long Collaborative Studies".into()), Some("Very Long Collaborative Studies".into())));
            let _ = paint_top_bar(&mut app, &ctx, size);
            let _ = paint_top_bar(&mut app, &ctx, size);
            let pill = komaphone_workspace::control_rect(&ctx, "world.canvasMenu").expect("pill");
            assert!(pill.width() <= 164.5, "{theme:?}: pill exceeded 1280x720 budget: {pill:?}");
            let sync_pill = komaphone_workspace::control_rect(&ctx, "world.syncPill").expect("syncPill");
            let rev = komaphone_workspace::control_rect(&ctx, "world.revision").expect("revision");
            let share = komaphone_workspace::control_rect(&ctx, "world.share").expect("share");
            assert!(pill.right() <= sync_pill.left() + 0.1, "{theme:?}: pill overlaps syncPill: {pill:?} vs {sync_pill:?}");
            assert!(sync_pill.right() <= rev.left() + 0.1, "{theme:?}: syncPill overlaps revision");
            assert!(rev.right() <= share.left() + 0.1, "{theme:?}: revision overlaps share");

            // 5. Local mode uses Local catalog & Local folder store without Shared bleed.
            let l1 = canvas_id(0xB1);
            let l2 = canvas_id(0xB2);
            let local_items = vec![summary(l1, local_owner, "Local Sketch"), summary(l2, local_owner, "local sketch")];
            let local_ids = vec![l1, l2];
            app.ui.world.folders.assign_canvas(local_owner, l1, Some(&f_local_secret.id), &local_ids).unwrap();
            // Assign l2 ONLY in Shared folders -> must not leak into Local mode.
            app.ui.world.folders.assign_canvas(shared_owner, l2, Some(&f_comics.id), &local_ids).unwrap();
            app.session.worlds.mode = WorldMode::Local;
            app.session.worlds.items = local_items.clone();
            app.session.worlds.active = Some(make_active_canvas(local_items[0].clone()));
            assert_eq!(resolve_active_canvas_folder(&app), (Some("Local Private".into()), Some("Local Private".into())));
            let _ = paint_top_bar(&mut app, &ctx, size);
            let texts = paint_top_bar(&mut app, &ctx, size);
            let pill = komaphone_workspace::control_rect(&ctx, "world.canvasMenu").expect("local pill");
            let local_status = komaphone_workspace::control_rect(&ctx, "world.localStatus").expect("localStatus");
            assert!(pill.width() <= 164.5, "{theme:?}: local pill exceeded budget: {pill:?}");
            assert!(pill.right() <= local_status.left() + 0.1, "{theme:?}: local pill overlaps localStatus");
            let inside = pill_texts(&texts, pill);
            assert!(inside.iter().any(|t| t.contains("Local Private")), "{theme:?}: expected Local folder prefix: {inside:?}");

            // Local l2 is unfiled in Local store (even though assigned in Shared store) -> plain name!
            app.session.worlds.active = Some(make_active_canvas(local_items[1].clone()));
            assert_eq!(resolve_active_canvas_folder(&app), (None, None));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn review_speed_pill_and_counter_have_zero_x_shift_with_open_popover() {
        use super::{ActiveTransport, HUD_REVIEW_SPEED_POPUP_ID, format_speed, transport_pill};
        use egui::{Id, Popup, pos2};
        use photocraft_engine::scene::shared::review::{Interval, ReviewState};

        let size = vec2(1280.0, 720.0);
        let canvas_rect = Rect::from_min_max(pos2(44.0, 44.0), pos2(1010.0, 720.0));
        let spatial_rect = Rect::from_min_max(pos2(830.0, 682.0), pos2(1000.0, 710.0));
        let total: u64 = 15_264;
        let speeds = [0.25, 0.5, 1.0, 1.25, 2.5, 10.0, 40.0, 128.0, 512.0, 4096.0];
        let positions = [0_u64, 7, 99, 1_234, 15_264];

        let run_frame = |app: &mut PhotocraftApp, ctx: &egui::Context, interval: &Interval| -> Vec<(String, Rect)> {
            let transport = ActiveTransport::Review(interval.clone());
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), ..Default::default() }, |ui| {
                let _ = transport_pill(app, ui.ctx(), canvas_rect, &transport, spatial_rect);
            });
            let mut texts = Vec::new();
            fn visit(shape: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect)>) {
                match shape {
                    egui::Shape::Text(t) => {
                        let r = t.visual_bounding_rect().intersect(clip);
                        if r.is_positive() {
                            out.push((t.galley.text().to_owned(), r));
                        }
                    }
                    egui::Shape::Vec(list) => {
                        for s in list {
                            visit(s, clip, out);
                        }
                    }
                    _ => {}
                }
            }
            for clipped in &out.shapes {
                visit(&clipped.shape, clipped.clip_rect, &mut texts);
            }
            out.textures_delta.clear();
            texts
        };

        let assert_same_x = |label: &str, theme: ThemeKind, speed: f64, pos: u64, base: Rect, cur: Rect| {
            assert!(
                (cur.left() - base.left()).abs() < 0.01
                    && (cur.right() - base.right()).abs() < 0.01
                    && (cur.width() - base.width()).abs() < 0.01
                    && (cur.center().x - base.center().x).abs() < 0.01
                    && (cur.top() - base.top()).abs() < 0.01
                    && (cur.bottom() - base.bottom()).abs() < 0.01,
                "{theme:?} speed={speed} pos={pos}: `{label}` shifted: base={base:?} cur={cur:?}"
            );
        };

        for theme in [ThemeKind::ProMedium, ThemeKind::ProLight] {
            let worlds_dir = tempfile::tempdir().unwrap();
            let shared_owner = owner(0x3001);
            let shared_dev = device(0x3002);
            let cid = canvas_id(0x3003);
            let info = summary(cid, shared_owner, "Review Bounce Test");
            let mut canvas = make_active_canvas(info.clone());
            let mut interval = Interval { start_exclusive: 0, end_inclusive: total, position: 0, playing: false, speed: 1.0, fractional_ms: 0.0 };
            canvas.viewer.review =
                Some(ReviewState { canvas: cid, viewer: shared_owner, baseline_revision: 0, reviewed_revision: 0, interval: Some(interval.clone()) });

            let mut app = PhotocraftApp::new(Session::new(), Services::default());
            app.session.enable_worlds(worlds_dir.path().join("worlds.sqlite3"), Default::default()).unwrap();
            app.ui.komaphone.enabled = true;
            app.custom_titlebar = true;
            app.ui.theme = theme;
            app.session.worlds.mode = WorldMode::Shared;
            app.session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: shared_owner, device: shared_dev });
            app.session.worlds.items = vec![info];
            app.session.worlds.active = Some(canvas);

            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, theme);
            let popup_id = Id::unique(HUD_REVIEW_SPEED_POPUP_ID);

            // Settle font stack and transport layout, then open and settle the Review speed popover.
            for _ in 0..4 {
                let _ = run_frame(&mut app, &ctx, &interval);
            }
            Popup::open_id(&ctx, popup_id);
            for _ in 0..4 {
                let _ = run_frame(&mut app, &ctx, &interval);
            }

            let base_pill = komaphone_workspace::control_rect(&ctx, "world.transport.pill").expect("transport pill");
            let base_speed = komaphone_workspace::control_rect(&ctx, "world.transport.speed").expect("speed pill");
            let base_slider = komaphone_workspace::control_rect(&ctx, "world.transport.speed.slider").expect("speed slider");
            let base_popup = ctx.read_response(popup_id).expect("open speed popover").rect;
            assert!(
                base_popup.bottom() <= base_speed.top() + 1.0 && base_popup.bottom() >= base_speed.top() - 16.0,
                "{theme:?}: expected settled popover anchored above speed pill: popup={base_popup:?} speed={base_speed:?}"
            );

            for &pos in &positions {
                for &speed in &speeds {
                    interval.position = pos;
                    interval.speed = speed;
                    if let Some(active) = app.session.worlds.active.as_mut()
                        && let Some(rev) = active.viewer.review.as_mut()
                    {
                        rev.interval = Some(interval.clone());
                    }

                    // Run two frames per state so any Area/Popup cached-size feedback loop is caught.
                    let _ = run_frame(&mut app, &ctx, &interval);
                    let texts = run_frame(&mut app, &ctx, &interval);

                    let pill = komaphone_workspace::control_rect(&ctx, "world.transport.pill").expect("transport pill");
                    let speed_rect = komaphone_workspace::control_rect(&ctx, "world.transport.speed").expect("speed pill");
                    let slider_rect = komaphone_workspace::control_rect(&ctx, "world.transport.speed.slider").expect("speed slider");
                    let popup_rect = ctx.read_response(popup_id).expect("open speed popover").rect;

                    assert_same_x("world.transport.pill", theme, speed, pos, base_pill, pill);
                    assert_same_x("world.transport.speed", theme, speed, pos, base_speed, speed_rect);
                    assert_same_x("review speed popover", theme, speed, pos, base_popup, popup_rect);
                    assert_same_x("world.transport.speed.slider", theme, speed, pos, base_slider, slider_rect);

                    // Verify speed label renders cleanly centered inside the fixed-width speed pill without truncation.
                    let expected_speed = format_speed(speed);
                    let speed_texts = pill_texts(&texts, speed_rect);
                    assert!(
                        speed_texts.iter().any(|t| t == &expected_speed),
                        "{theme:?} speed={speed} pos={pos}: expected `{expected_speed}` inside {speed_rect:?}, got {speed_texts:?}"
                    );
                    let counter_expected = format!("{pos}/{total}");
                    let pill_all_texts = pill_texts(&texts, pill);
                    assert!(
                        pill_all_texts.iter().any(|t| t == &counter_expected),
                        "{theme:?} speed={speed} pos={pos}: expected `{counter_expected}` inside transport pill, got {pill_all_texts:?}"
                    );
                }
            }

            // Confirm every speed string across 0.25..=4096 fits comfortably inside the fixed pill width.
            for sample_speed in [0.25, 0.33, 0.5, 0.75, 1.0, 1.25, 1.5, 2.5, 8.88, 9.99, 10.0, 12.5, 40.0, 128.0, 512.0, 1024.0, 4096.0] {
                let label = format_speed(sample_speed);
                let text_w = ctx.fonts_mut(|f| f.layout_no_wrap(label.clone(), egui::FontId::proportional(11.0), Color32::WHITE).size().x);
                assert!(
                    text_w + 10.0 <= base_speed.width(),
                    "{theme:?}: `{label}` ({text_w:.1}px) too tight for fixed speed pill width {:.1}px",
                    base_speed.width()
                );
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "opt-in offscreen wgpu PNG screenshot capture (set KOMAPHONE_REVIEW_SPEED_SHOT)"]
    fn render_review_speed_popover_screenshot() {
        use super::HUD_REVIEW_SPEED_POPUP_ID;
        use egui::{Id, Popup};
        use photocraft_engine::paint::{BrushSettings, presets};
        use photocraft_engine::scene::{
            RegionKey, Srgba, Stroke, StrokeId,
            shared::{
                AcceptedOp, Edit, OpId, WorldOp,
                review::{Interval, ReviewState},
            },
        };
        use photocraft_engine::world_brush::to_stroke_brush;

        let out_path = std::env::var_os("KOMAPHONE_REVIEW_SPEED_SHOT").expect("set KOMAPHONE_REVIEW_SPEED_SHOT");
        let _worlds_dir = tempfile::tempdir().unwrap();
        let worlds_path = _worlds_dir.path().to_path_buf();
        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        let mut harness = egui_kittest::Harness::builder()
            .with_size(vec2(1280.0, 720.0))
            .with_pixels_per_point(1.0)
            .with_max_steps(64)
            .with_render_options(render_options)
            .wgpu()
            .build_eframe(move |cc| {
                let services = Services {
                    check_updates: Some(Box::new(|| {
                        let (tx, rx) = std::sync::mpsc::channel();
                        let _ = tx.send(Ok(None));
                        Ok(rx)
                    })),
                    ..Services::default()
                };
                let mut app = PhotocraftApp::new(Session::new(), services);
                app.session.enable_local_worlds(worlds_path).unwrap();
                app.session.worlds.mode = WorldMode::Local;
                let _ = app.run("komaphone.world.create", serde_json::json!({"name": "Sunset Mural"})).unwrap();
                app.ui.komaphone.enabled = true;
                app.ui.komaphone.home_open = false;
                app.ui.komaphone.home_gallery_requested = true;
                app.custom_titlebar = true;
                app.ui.theme = ThemeKind::ProMedium;
                app.ui.world.open = true;
                PhotocraftApp::setup_context(&cc.egui_ctx, app.ui.theme);
                if let Some(rs) = cc.wgpu_render_state.as_ref() {
                    app.set_wgpu(rs.clone());
                }
                app
            });
        // Drain the async create/open reply from LocalWorldWorker before injecting our 15,264-revision review snapshot.
        let wait_open = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while harness.state().session.worlds.active.is_none() && std::time::Instant::now() < wait_open {
            harness.run_steps(2);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        harness.run_steps(4);

        let (cid, shared_owner, shared_dev) = {
            let worlds = &harness.state().session.worlds;
            let acct = worlds.local_account.clone().unwrap();
            let cid = worlds.active.as_ref().expect("local canvas opened").info.canvas;
            (cid, acct.profile, acct.device)
        };
        let mut world = WorldState::new(cid, shared_owner, "Sunset Mural".into()).unwrap();
        let make_stroke = |id: u128, pts: Vec<[f64; 2]>, size: f32, color: [f32; 4]| {
            let mut brush: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").unwrap().brush;
            brush.size = size;
            brush.hardness = 0.88;
            brush.opacity = color[3];
            brush.color = color;
            brush.seed = 400 + id as u64;
            let sb = to_stroke_brush(&brush, 1.0, false).unwrap();
            Stroke {
                id: StrokeId::new(&format!("{:032x}", 0xD000 + id)).unwrap(),
                canvas: cid,
                owner: shared_owner,
                revision: 0,
                anchor: RegionKey::default(),
                points: pts,
                width: f64::from(size),
                color: Srgba { rgba: color },
                erase: false,
                brush: Some(Box::new(sb)),
                samples: None,
                layer: 0,
                preserve_alpha: false,
            }
        };
        let strokes = [
            (1, 0, vec![[-360.0, -90.0], [360.0, -90.0]], 220.0, [0.36, 0.62, 0.88, 1.0]),
            (2, 0, vec![[-340.0, 20.0], [-90.0, -45.0], [120.0, 15.0], [340.0, -35.0]], 115.0, [0.90, 0.56, 0.34, 0.96]),
            (3, 1, vec![[-300.0, 115.0], [0.0, 55.0], [300.0, 110.0]], 135.0, [0.22, 0.48, 0.42, 1.0]),
            (4, 1, vec![[-160.0, 40.0], [0.0, -95.0], [160.0, 40.0]], 40.0, [0.84, 0.34, 0.26, 1.0]),
            (5, 2, vec![[-160.0, 40.0], [0.0, -95.0], [160.0, 40.0], [-160.0, 40.0]], 7.0, [0.14, 0.17, 0.24, 1.0]),
            (6, 2, vec![[175.0, -110.0], [178.0, -110.0]], 68.0, [0.98, 0.88, 0.46, 0.98]),
        ];
        for (idx, layer, pts, width, color) in strokes {
            let rev = world.revision + 1;
            let seq = world.next_sequence(shared_dev).unwrap();
            let mut stroke = make_stroke(idx, pts, width, color);
            stroke.layer = layer;
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&format!("{:032x}", 0xE000 + idx)).unwrap(),
                        canvas: cid,
                        author: shared_owner,
                        device: shared_dev,
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        while world.revision < 15_264 {
            let rev = world.revision + 1;
            let seq = world.next_sequence(shared_dev).unwrap();
            let exp = world.layers_revision;
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&format!("{:032x}", 0x10_0000 + u128::from(rev))).unwrap(),
                        canvas: cid,
                        author: shared_owner,
                        device: shared_dev,
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::UpdateLayer {
                            layer: 7,
                            name: "Sketch Notes".into(),
                            opacity: if rev % 2 == 0 { 0.50 } else { 0.51 },
                            locked: false,
                            blend_mode: photocraft_engine::scene::shared::LayerBlendMode::Normal,
                            lock_alpha: false,
                            expected_revision: exp,
                        },
                    },
                })
                .unwrap();
        }
        let mut info = summary(cid, shared_owner, "Sunset Mural");
        info.revision = world.revision;
        let world_arc = Arc::new(world);
        let interval = Interval { start_exclusive: 0, end_inclusive: 15_264, position: 1_234, playing: false, speed: 128.0, fractional_ms: 0.0 };
        let canvas = Canvas {
            viewer: Viewer {
                camera: coordinates::home(cid),
                bookmarks: vec![],
                review: Some(ReviewState { canvas: cid, viewer: shared_owner, baseline_revision: 0, reviewed_revision: 0, interval: Some(interval) }),
                active_layer: 0,
                hidden_layers: 0,
            },
            info: info.clone(),
            canonical: Arc::clone(&world_arc),
            display: world_arc,
            pending: 0,
            notice: None,
        };
        harness.state_mut().session.worlds.items = vec![info];
        harness.state_mut().session.worlds.active = Some(canvas);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        for _ in 0..40 {
            harness.run_steps(2);
            let snap = crate::control::inspect(harness.state(), &harness.ctx);
            if !snap["worldRender"]["rendered_revision"].is_null() && snap["worldRender"]["stats"]["is_refining"].as_bool() == Some(false) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
        }
        Popup::open_id(&harness.ctx, Id::unique(HUD_REVIEW_SPEED_POPUP_ID));
        harness.run_steps(6);
        // Dismiss any synthetic-revision persistence toast from our in-memory 15,264-rev review snapshot.
        if let Some(err) = harness.state().session.worlds.error.clone() {
            harness.ctx.data_mut(|d| d.insert_temp::<String>(Id::unique(super::TOAST_DISMISSED_ID), err));
        }
        harness.state_mut().ui.world.message = None;
        harness.run_steps(4);
        assert!(komaphone_workspace::control_rect(&harness.ctx, "world.toast").is_none(), "toast should not obscure review popover");
        assert!(komaphone_workspace::control_rect(&harness.ctx, "world.transport.speed").is_some(), "missing review speed pill");
        assert!(komaphone_workspace::control_rect(&harness.ctx, "world.transport.speed.slider").is_some(), "missing open speed popover slider");
        let image = harness.render().expect("wgpu render");
        let path = std::path::Path::new(&out_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        image.save(path).expect("save screenshot");
    }
}
