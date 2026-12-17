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
use photocraft_engine::scene::shared::{WorldLayer, review::Interval, tours::TourPlayback};
use photocraft_paint::{MAX_BRUSH_SIZE, SmudgeMode, SmudgeSettings, TipShape};
use serde_json::{Value, json};

use crate::komaphone_account::{PostSignInTarget, open_sign_in_gate, semantic_emerald};
use crate::komaphone_workspace::{UNBOUNDED_CANVAS_LABEL, deep_canvas_scale_label, forget_rect, forget_rects, home_back_button, open_home, remember};
use crate::theme::{self, Tokens};
use crate::{PhotocraftApp, Tool, icons, widgets};

use super::{
    BLENDER_PRESET_BUTTONS, CanvasId, WorldDockTab, WorldLineCap, WorldLineOptions, WorldLineStyle, WorldTool, active_world_tool, can_retry_unfinished,
    fly_to_peer_camera, is_right_dock_visible, line, panels, refresh_locked_width_from_brush, retry_unfinished, reviewing, run, scene, select_world_tool_kind,
    set_right_dock_visible, sync_line_lock_width, sync_lock_width, sync_world_tool,
};

pub(super) const HEADER_HEIGHT: f32 = 44.0;
pub(super) const LEFT_RAIL_WIDTH: f32 = 44.0;

const CONTROL_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const CONTROL_HEIGHT: f32 = 24.0;
const MODE_TOGGLE_WIDTH: f32 = 108.0;
const SLIDER_MAX_BRUSH_SIZE: f32 = 500.0;
const DEFAULT_BRUSH_SIZE: f32 = 20.0;

const SYNC_POPUP_ID: &str = "world-sync-popover";
const PEERS_POPUP_ID: &str = "world-peers-popover";
const BLENDER_TUNE_POPUP_ID: &str = "world-blender-tune-popup";
const LINE_STYLE_POPUP_ID: &str = "world-line-style-popup";
const LINE_ARROWS_POPUP_ID: &str = "world-line-arrows-popup";
const HUD_LAYERS_POPUP_ID: &str = "world-hud-layers-popover";
const HUD_BOOKMARKS_POPUP_ID: &str = "world-hud-bookmarks-popover";
const TOAST_DISMISSED_ID: &str = "world-toast-dismissed";
const TRANSPORT_WIDTH_ID: &str = "world-transport-width";

pub(super) const BLENDER_TUNE_CONTROL_IDS: [&str; 5] =
    ["world.blender.strength", "world.blender.blurStrength", "world.blender.radius", "world.blender.colorRate", "world.blender.allLayers"];

const BRUSH_VALUE_IDS: [&str; 4] = ["world.width", "world.opacity", "world.brush.lockWidth", "world.lockWidth"];
const STUDIO_BRUSH_ONLY_IDS: [&str; 5] = ["world.brush.preset", "world.brush.presets", "world.brush.settings", "world.flow", "world.hardness"];
const FILL_OPTION_IDS: [&str; 4] = ["world.fill.tolerance", "world.fill.expand", "world.fill.antiAlias", "world.fill.allLayers"];
const LINE_BUTTON_IDS: [&str; 2] = ["world.line.style", "world.line.arrows"];
const LINE_STYLE_POPUP_IDS: [&str; 6] =
    ["world.line.style.solid", "world.line.style.dashed", "world.line.style.dotted", "world.line.cap.round", "world.line.cap.flat", "world.line.cap.square"];
const LINE_ARROW_POPUP_IDS: [&str; 5] =
    ["world.line.arrowStart", "world.line.arrowEnd", "world.line.arrowWidth", "world.line.arrowLength", "world.line.arrowConcavity"];
const TRANSPORT_IDS: [&str; 6] =
    ["world.transport.pill", "world.transport.playPause", "world.transport.exit", "world.transport.scrub", "world.transport.speed", "world.transport.markSeen"];
const ALL_TOOL_IDS: [&str; 8] = [
    "world.tool.brush",
    "world.tool.pencil",
    "world.tool.eraser",
    "world.tool.blender",
    "world.tool.fill",
    "world.tool.line",
    "world.tool.eyedropper",
    "world.tool.pan",
];
const REVIEW_SPEEDS: [f64; 6] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0];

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
    active_name: Option<&'a str>,
    sync: &'a SyncInfo,
    unseen: u64,
    name_max_w: f32,
}

#[derive(Clone, Copy)]
struct HeaderSpans {
    left_end: f32,
    center_left: f32,
    center_right: f32,
    right_start: f32,
}

// ------------------------------------------------------------------ 1. Top Spatial Header

/// Single slim `44 px` custom-titlebar-integrated header for Shared Canvases.
pub(super) fn top_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    let sync = compute_sync_info(app, &tokens);
    let connected = app.session.worlds.connected();
    let active_name = if connected { app.session.worlds.active.as_ref().map(|a| a.info.name.clone()) } else { None };
    let unseen = unseen_change_count(app);
    let peers = if connected { collect_remote_peers(app) } else { Vec::new() };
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
                    top_bar_left(app, ui, TopBarLeft { active_name: active_name.as_deref(), sync: &sync, unseen, name_max_w }, &tokens);
                    ui.cursor().left()
                })
                .inner;

            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 6.0 } else { full.right() };
            let right_rect = Rect::from_min_max(pos2(left_end.min(right_edge), full.top()), pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
            right_ui.spacing_mut().item_spacing.x = spacing;
            top_bar_right(app, &mut right_ui, &peers, compact, connected && active_name.is_some(), &tokens);
            let right_start = right_ui.cursor().right();

            let (center_left, center_right) = top_bar_center(app, ui, full, left_end, right_start);
            top_bar_drag_spacers(app, ui, full, HeaderSpans { left_end, center_left, center_right, right_start });

            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
}

fn top_bar_left(app: &mut PhotocraftApp, ui: &mut Ui, info: TopBarLeft<'_>, tokens: &Tokens) {
    let TopBarLeft { active_name, sync, unseen, name_max_w } = info;
    let visual_enabled = !app.ui.world.has_stranded_draft() && ui.is_enabled();
    let home_resp = home_back_button(ui, visual_enabled).on_hover_text("Return to Komaphone Home without closing open drawings");
    remember(ui, "world.home", &home_resp);
    if home_resp.clicked() && !app.ui.world.unfinished() {
        open_home(app);
    }

    let menu_label = active_name.unwrap_or("Shared Canvases");
    let menu_resp = paint_dropdown_pill(
        ui,
        DropdownSpec {
            label: menu_label,
            icon: None,
            max_width: name_max_w,
            active: app.ui.world.canvas_gallery_open,
            enabled: visual_enabled,
            text_color: tokens.text,
        },
        tokens,
    );
    let menu_tip = if let Some(name) = active_name {
        format!("{name} - open Canvas Gallery to switch, create, or manage canvases")
    } else {
        "Open Canvas Gallery or sign in to choose a Shared Canvas".to_owned()
    };
    menu_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_enabled, menu_label));
    let menu_resp = attach_tooltip(menu_resp, &menu_tip, visual_enabled);
    remember(ui, "world.canvasMenu", &menu_resp);
    if active_name.is_some() {
        remember(ui, "world.activeName", &menu_resp);
    } else {
        forget_rect(ui.ctx(), "world.activeName");
    }
    if visual_enabled && menu_resp.clicked() && !app.ui.world.unfinished() {
        if app.session.worlds.connected() {
            app.ui.world.canvas_gallery_open = true;
        } else {
            open_sign_in_gate(app, Some(PostSignInTarget::SharedCanvases), None);
        }
    }

    sync_pill_with_popover(app, ui, sync, tokens);

    if unseen > 0 {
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
        forget_rects(ui.ctx(), ["world.sync.retry", "world.sync.copyRetained"]);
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
    if let Some(notice) = app.session.worlds.active.as_ref().and_then(|a| a.notice.as_deref()).or(app.session.worlds.notice.as_deref()) {
        ui.add(egui::Label::new(RichText::new(notice).size(11.0).color(tokens.text_dim)).wrap().selectable(false));
    }

    sync_popover_actions(app, ui, sync);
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

fn top_bar_right(app: &mut PhotocraftApp, ui: &mut Ui, peers: &[PeerEntry], compact: bool, can_share: bool, tokens: &Tokens) {
    crate::komaphone_account::pill(app, ui);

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

fn top_bar_center(app: &mut PhotocraftApp, ui: &mut Ui, full: Rect, left_end: f32, right_start: f32) -> (f32, f32) {
    let min_x = (left_end + 8.0).min(right_start);
    let max_x = (right_start - 8.0).max(min_x);
    let avail = max_x - min_x;
    let desired_left = (full.center().x - MODE_TOGGLE_WIDTH * 0.5).clamp(min_x, (max_x - MODE_TOGGLE_WIDTH).max(min_x));
    let center_rect = Rect::from_min_max(pos2(desired_left, full.top()), pos2((desired_left + avail).min(max_x), full.bottom()));
    let mut center_ui = ui.new_child(UiBuilder::new().max_rect(center_rect).layout(Layout::left_to_right(Align::Center)));
    center_ui.shrink_clip_rect(center_rect);
    crate::komaphone_studio::mode_toggle(app, &mut center_ui);
    (desired_left, center_ui.cursor().left().min(max_x))
}

fn top_bar_drag_spacers(app: &PhotocraftApp, ui: &mut Ui, full: Rect, spans: HeaderSpans) {
    let make_gap = |a: f32, b: f32| {
        let l = a + 4.0;
        let r = b - 4.0;
        (r > l + 4.0).then(|| Rect::from_min_max(pos2(l, full.top()), pos2(r, full.bottom())))
    };
    let gap_l = make_gap(spans.left_end, spans.center_left);
    let gap_r = make_gap(spans.center_right, spans.right_start);
    let modal_drag = match (gap_l, gap_r) {
        (Some(l), Some(r)) if l.width() >= r.width() => l,
        (Some(_), Some(r)) => r,
        (Some(l), None) => l,
        (None, Some(r)) => r,
        (None, None) => Rect::NOTHING,
    };
    ui.ctx().data_mut(|data| data.insert_temp::<Rect>(crate::titlebar::modal_drag_area_id(), modal_drag));
    for (salt, rect) in [("komaphone-world-drag-l", gap_l), ("komaphone-world-drag-r", gap_r)] {
        if let Some(rect) = rect {
            let response = ui.interact(rect, Id::unique(salt), Sense::click_and_drag());
            if response.drag_started() && app.custom_titlebar {
                crate::titlebar::start_os_move(ui.ctx());
            }
            if response.double_clicked() && app.custom_titlebar {
                let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
                ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            }
        }
    }
}

// ------------------------------------------------------------------ 2. Left SVG Icon Rail

/// Slim `44 px` docked left icon rail with the Shared Canvas tools, FG/BG/Swap, and Undo/Redo mine.
pub(super) fn left_tool_rail(app: &mut PhotocraftApp, ui: &mut Ui) {
    if !app.session.worlds.connected() || app.session.worlds.active.is_none() {
        forget_rects(ui.ctx(), ALL_TOOL_IDS.iter().copied());
        forget_rects(ui.ctx(), ["world.color", "world.color.bg", "world.color.swap", "komaphone.world.undo", "komaphone.world.redo"]);
        return;
    }
    sync_world_tool(app);
    let studio_mode = enforce_world_mode_tool(app, ui.ctx());
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(6, 8);
    let idle = !app.ui.world.unfinished();
    let visual_idle = !app.ui.world.has_stranded_draft();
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
                    (WorldTool::Blender, "droplet", "world.tool.blender", "Color Smudge / Blender (M)", "Blender"),
                    (WorldTool::Fill, "paint-bucket", "world.tool.fill", "Paint Bucket Fill (G)", "Fill"),
                    (
                        WorldTool::Line,
                        "slash",
                        "world.tool.line",
                        "Line (U) - drag for straight lines (Shift: 45\u{00b0} snap, Space: move, Esc: cancel)",
                        "Line",
                    ),
                    (WorldTool::Eyedropper, "pipette", "world.tool.eyedropper", "Eyedropper / Pick color (I, or Alt+click)", "Pick color"),
                    (WorldTool::Pan, "hand", "world.tool.pan", "Pan canvas (or hold Space)", "Pan"),
                ] {
                    if target == WorldTool::Blender && !studio_mode {
                        continue;
                    }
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
                rail_color_chips(app, ui, &tokens);

                ui.add_space(5.0);
                widgets::hairline(ui);
                ui.add_space(4.0);
                rail_history_button(app, ui, ("undo-2", "komaphone.world.undo", "Undo mine (Ctrl+Z) - only undoes your edits"), visual_editing, &tokens);
                rail_history_button(app, ui, ("redo-2", "komaphone.world.redo", "Redo mine (Ctrl+Y)"), visual_editing, &tokens);
            });
        },
    );
}

fn rail_color_chips(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let chip = 18.0_f32;
    let step = 10.0_f32;
    let group = chip + step;
    let (rect, _) = ui.allocate_exact_size(vec2(32.0, 44.0), Sense::hover());
    let left = (rect.center().x - group * 0.5).round();
    let swap_rect = Rect::from_min_size(pos2(left + group - 13.0, rect.top()), vec2(13.0, 13.0));
    let fg_rect = Rect::from_min_size(pos2(left, rect.top() + 16.0), vec2(chip, chip));
    let bg_rect = fg_rect.translate(vec2(step, step));

    // Interact background first so foreground wins clicks on the overlapping corner.
    let bg_resp = ui.interact(bg_rect, ui.scope_id().with("world-bg-chip"), Sense::click());
    let fg_resp = ui.interact(fg_rect, ui.scope_id().with("world-fg-chip"), Sense::click());
    let swap_resp = ui.interact(swap_rect, ui.scope_id().with("world-swap-chip"), Sense::click());

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let radius = CornerRadius::same(2);
        let paint_chip = |r: Rect, color: Color32| {
            p.rect_filled(r, radius, color);
            p.rect_stroke(r, radius, Stroke::new(1.0, tokens.text.gamma_multiply(0.9)), StrokeKind::Inside);
            p.rect_stroke(r, radius, Stroke::new(1.0, tokens.field_border), StrokeKind::Outside);
        };
        paint_chip(bg_rect, rgba_to_color32(app.session.tools.background));
        p.rect_filled(fg_rect.expand(1.5), CornerRadius::same(CHIP_RADIUS), tokens.chrome);
        paint_chip(fg_rect, rgba_to_color32(app.session.tools.foreground));
        if swap_resp.hovered() {
            p.rect_filled(swap_rect.expand(2.0), CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        crate::swap_arrow::paint(p, swap_rect.min, if swap_resp.hovered() { tokens.text } else { tokens.icon });
    }

    fg_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tl!("Foreground Color")));
    bg_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tl!("Background Color")));
    swap_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Swap foreground and background colors"));
    let fg_resp = attach_tooltip(fg_resp, "Foreground color", true);
    let bg_resp = attach_tooltip(bg_resp, "Background color", true);
    let swap_resp = attach_tooltip(swap_resp, "Swap foreground and background colors (X)", true);
    remember(ui, "world.color", &fg_resp);
    remember(ui, "world.color.bg", &bg_resp);
    remember(ui, "world.color.swap", &swap_resp);

    if fg_resp.clicked() {
        app.ui.world.message = None;
        app.ui.color_panel.background = false;
        let _ = crate::color_picker_ui::open(app, "foreground");
    } else if bg_resp.clicked() {
        app.ui.world.message = None;
        app.ui.color_panel.background = true;
        let _ = crate::color_picker_ui::open(app, "background");
    } else if swap_resp.clicked() {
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

fn enforce_world_mode_tool(app: &mut PhotocraftApp, ctx: &Context) -> bool {
    let studio_mode = app.ui.komaphone.studio_mode;
    if !studio_mode {
        if app.ui.world.tool == WorldTool::Blender && !app.ui.world.unfinished() {
            select_world_tool_kind(app, WorldTool::Brush);
        }
        forget_rect(ctx, "world.tool.blender");
        if app.ui.world.tool != WorldTool::Blender {
            forget_blender_controls(ctx);
        }
    }
    studio_mode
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

    let studio_mode = app.ui.komaphone.studio_mode;
    let simple_pill_rect = if studio_mode {
        studio_brush_pill(app, ctx, canvas_rect);
        None
    } else {
        simple_brush_pill(app, ctx, canvas_rect)
    };

    app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(MAX_BRUSH_SIZE));
    app.ui.world.tools.color = app.session.tools.foreground;

    let spatial_rect = spatial_hud_pill(app, ctx, canvas_rect, &snapshot);

    let transport_rect = if let Some(ref transport) = snapshot.transport {
        Some(transport_pill(app, ctx, canvas_rect, transport, simple_pill_rect, spatial_rect))
    } else {
        forget_rects(ctx, TRANSPORT_IDS.iter().copied());
        ctx.data_mut(|d| d.remove::<f32>(Id::unique(TRANSPORT_WIDTH_ID)));
        None
    };

    if !is_right_dock_visible(app) {
        reopen_dock_handle(app, ctx, canvas_rect);
    }

    let floor_y =
        [transport_rect, simple_pill_rect, Some(spatial_rect)].into_iter().flatten().map(|r| r.top() - 8.0).fold(canvas_rect.bottom() - 10.0, f32::min);
    transient_toast(app, ctx, canvas_rect, floor_y);
}

/// Renders only the transient message/error toast when no canvas drawing area is active.
pub(super) fn floating_toast_only(app: &mut PhotocraftApp, ctx: &Context, bounds: Rect) {
    if bounds.is_positive() {
        transient_toast(app, ctx, bounds, bounds.bottom() - 14.0);
    }
}

fn simple_brush_pill(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect) -> Option<Rect> {
    forget_rects(ctx, STUDIO_BRUSH_ONLY_IDS.iter().copied());
    forget_blender_controls(ctx);
    forget_rect(ctx, "world.fill.antiAlias");

    let wtool = app.ui.world.tool;
    let visual_editing = !app.ui.world.has_stranded_draft() && !reviewing(app);
    let brush_idle = visual_editing && !app.ui.world.is_actively_drawing();
    match wtool {
        WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser | WorldTool::Blender => {
            forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
            forget_line_controls(ctx);
            let anchor = PillAnchor {
                id: "world-simple-pill",
                pivot: Align2::LEFT_BOTTOM,
                pos: pos2(canvas_rect.left() + 10.0, canvas_rect.bottom() - 10.0),
                bounds: canvas_rect,
                margin: Margin::symmetric(10, 5),
            };
            let (rect, ()) = floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
                ui.horizontal(|ui| {
                    ui.set_height(CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let before = app.session.tools.brush.clone();
                    let mut brush = before.clone();
                    let size_changed = size_control(ui, "world-simple-size", 92.0, &mut brush.size, visual_editing, tokens);
                    widgets::vline(ui, 18.0);
                    ui.add(egui::Label::new(RichText::new("Opac").size(11.5).color(tokens.text_dim)).selectable(false));
                    percent_field(ui, &mut brush.opacity, "world.opacity", "Brush opacity", visual_editing);
                    widgets::vline(ui, 18.0);
                    let locked = app.ui.world.tools.lock_width;
                    let toggled = paint_lock_width_toggle(ui, locked, visual_editing, tokens);
                    commit_world_brush(app, ui.ctx(), &before, &brush, brush_idle);
                    sync_lock_width(app, brush_idle, if toggled { !locked } else { locked }, toggled, size_changed);
                });
            });
            Some(rect)
        }
        WorldTool::Fill => {
            forget_rects(ctx, BRUSH_VALUE_IDS.iter().copied());
            forget_line_controls(ctx);
            let anchor = PillAnchor {
                id: "world-simple-pill",
                pivot: Align2::LEFT_BOTTOM,
                pos: pos2(canvas_rect.left() + 10.0, canvas_rect.bottom() - 10.0),
                bounds: canvas_rect,
                margin: Margin::symmetric(10, 5),
            };
            let (rect, ()) = floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
                ui.horizontal(|ui| {
                    ui.set_height(CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    fill_options_row(app, ui, visual_editing, false, tokens);
                });
            });
            Some(rect)
        }
        WorldTool::Line => {
            forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
            let anchor = PillAnchor {
                id: "world-simple-pill",
                pivot: Align2::LEFT_BOTTOM,
                pos: pos2(canvas_rect.left() + 10.0, canvas_rect.bottom() - 10.0),
                bounds: canvas_rect,
                margin: Margin::symmetric(10, 5),
            };
            let (rect, ()) = floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
                ui.horizontal(|ui| {
                    ui.set_height(CONTROL_HEIGHT);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    line_options_row(app, ui, 88.0, ButtonState { selected: brush_idle, enabled: visual_editing }, false, tokens);
                });
            });
            Some(rect)
        }
        WorldTool::Eyedropper | WorldTool::Pan => {
            forget_rects(ctx, BRUSH_VALUE_IDS.iter().copied());
            forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
            forget_line_controls(ctx);
            None
        }
    }
}

fn studio_brush_pill(app: &mut PhotocraftApp, ctx: &Context, canvas_rect: Rect) {
    let wtool = app.ui.world.tool;
    if matches!(wtool, WorldTool::Eyedropper | WorldTool::Pan) {
        forget_rects(ctx, BRUSH_VALUE_IDS.iter().chain(STUDIO_BRUSH_ONLY_IDS.iter()).chain(FILL_OPTION_IDS.iter()).copied());
        forget_blender_controls(ctx);
        forget_line_controls(ctx);
        return;
    }
    let visual_editing = !app.ui.world.has_stranded_draft() && !reviewing(app);
    let brush_idle = visual_editing && !app.ui.world.is_actively_drawing();
    let tight = canvas_rect.width() < 860.0;
    let preset_w = if tight { 86.0 } else { 124.0 };
    let slider_w = if tight { 72.0 } else { 84.0 };
    let anchor = PillAnchor {
        id: "world-studio-pill",
        pivot: Align2::CENTER_TOP,
        pos: pos2(canvas_rect.center().x, canvas_rect.top() + 8.0),
        bounds: canvas_rect,
        margin: Margin::symmetric(8, 4),
    };
    floating_pill_area(app, ctx, anchor, |app, ui, tokens| {
        ui.horizontal(|ui| {
            ui.set_height(CONTROL_HEIGHT);
            ui.spacing_mut().item_spacing.x = 4.0;
            match wtool {
                WorldTool::Brush | WorldTool::Pencil | WorldTool::Eraser => {
                    forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
                    forget_blender_controls(ctx);
                    forget_line_controls(ctx);
                    studio_standard_brush_row(app, ui, preset_w, slider_w, ButtonState { selected: brush_idle, enabled: visual_editing }, tokens);
                }
                WorldTool::Blender => {
                    forget_rects(ctx, FILL_OPTION_IDS.iter().copied());
                    forget_rects(ctx, ["world.flow", "world.hardness"]);
                    forget_line_controls(ctx);
                    studio_blender_row(app, ui, preset_w, slider_w, ButtonState { selected: brush_idle, enabled: visual_editing }, tokens);
                }
                WorldTool::Fill => {
                    forget_rects(ctx, BRUSH_VALUE_IDS.iter().chain(STUDIO_BRUSH_ONLY_IDS.iter()).copied());
                    forget_blender_controls(ctx);
                    forget_line_controls(ctx);
                    fill_options_row(app, ui, visual_editing, true, tokens);
                }
                WorldTool::Line => {
                    forget_rects(ctx, STUDIO_BRUSH_ONLY_IDS.iter().chain(FILL_OPTION_IDS.iter()).copied());
                    forget_blender_controls(ctx);
                    line_options_row(app, ui, slider_w, ButtonState { selected: brush_idle, enabled: visual_editing }, true, tokens);
                }
                WorldTool::Eyedropper | WorldTool::Pan => {}
            }
        });
    });
}

fn studio_standard_brush_row(app: &mut PhotocraftApp, ui: &mut Ui, preset_w: f32, slider_w: f32, state: ButtonState, tokens: &Tokens) {
    let (idle, visual_editing) = (state.selected, state.enabled);
    preset_dropdown_button(app, ui, preset_w, idle, visual_editing, tokens);
    widgets::vline(ui, 18.0);

    let before = app.session.tools.brush.clone();
    let mut brush = before.clone();
    let active_tool = active_world_tool(app);
    let size_changed = size_control(ui, "world-studio-size", slider_w, &mut brush.size, visual_editing, tokens);
    widgets::vline(ui, 18.0);

    ui.add(egui::Label::new(RichText::new("Opac").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field(ui, &mut brush.opacity, "world.opacity", "Brush opacity", visual_editing);
    widgets::vline(ui, 18.0);

    ui.add(egui::Label::new(RichText::new("Flow").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field(ui, &mut brush.flow, "world.flow", "Brush flow", visual_editing);

    let show_hard = active_tool != Tool::Pencil && matches!(brush.tip, TipShape::Round);
    ui.allocate_ui_with_layout(vec2(76.0, CONTROL_HEIGHT), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(vec2(76.0, CONTROL_HEIGHT));
        ui.spacing_mut().item_spacing.x = 4.0;
        if show_hard {
            ui.add(egui::Label::new(RichText::new("Hard").size(11.5).color(tokens.text_dim)).selectable(false));
            percent_field(ui, &mut brush.hardness, "world.hardness", "Brush hardness", visual_editing);
        } else {
            forget_rect(ui.ctx(), "world.hardness");
        }
    });
    widgets::vline(ui, 18.0);

    let locked = app.ui.world.tools.lock_width;
    let toggled = paint_lock_width_toggle(ui, locked, visual_editing, tokens);
    widgets::vline(ui, 18.0);
    f5_settings_button(app, ui, idle, visual_editing, tokens);

    commit_world_brush(app, ui.ctx(), &before, &brush, idle);
    sync_lock_width(app, idle, if toggled { !locked } else { locked }, toggled, size_changed);
}

fn studio_blender_row(app: &mut PhotocraftApp, ui: &mut Ui, preset_w: f32, slider_w: f32, state: ButtonState, tokens: &Tokens) {
    let (idle, visual_editing) = (state.selected, state.enabled);
    preset_dropdown_button(app, ui, preset_w, idle, visual_editing, tokens);
    widgets::vline(ui, 18.0);

    let before = app.session.tools.brush.clone();
    let mut brush = before.clone();
    let mut smudge = brush.smudge.unwrap_or_default();
    let size_changed = size_control(ui, "world-studio-blender-size", slider_w, &mut brush.size, visual_editing, tokens);
    widgets::vline(ui, 18.0);

    ui.add(egui::Label::new(RichText::new("Opac").size(11.5).color(tokens.text_dim)).selectable(false));
    percent_field(ui, &mut brush.opacity, "world.opacity", "Blender opacity", visual_editing);
    widgets::vline(ui, 18.0);

    let current_preset = app.session.tools.current_preset.as_deref();
    let mut picked_preset: Option<&str> = None;
    for (preset_name, control_id, tooltip) in BLENDER_PRESET_BUTTONS {
        let selected = current_preset.is_some_and(|c| c.eq_ignore_ascii_case(preset_name));
        let resp = paint_pill_button(ui, blender_short_label(preset_name), selected, visual_editing, tokens);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, visual_editing, selected, preset_name));
        let resp = attach_tooltip(resp, tooltip, visual_editing);
        remember(ui, control_id, &resp);
        if visual_editing && resp.clicked() && idle {
            picked_preset = Some(preset_name);
        }
    }

    let smudge_changed = blender_tune_popover(ui, &mut smudge, visual_editing, tokens);
    widgets::vline(ui, 18.0);
    let locked = app.ui.world.tools.lock_width;
    let toggled = paint_lock_width_toggle(ui, locked, visual_editing, tokens);
    widgets::vline(ui, 18.0);
    f5_settings_button(app, ui, idle, visual_editing, tokens);

    if let Some(preset_name) = picked_preset {
        app.ui.world.message = None;
        let _ = app.run("tools.setBrush", json!({"preset": preset_name}));
        refresh_locked_width_from_brush(app);
    } else if idle {
        if smudge_changed || brush.smudge.is_none() {
            brush.smudge = Some(smudge);
        }
        commit_world_brush(app, ui.ctx(), &before, &brush, true);
    }
    sync_lock_width(app, idle, if toggled { !locked } else { locked }, toggled, size_changed);
}

fn blender_tune_popover(ui: &mut Ui, smudge: &mut SmudgeSettings, visual_editing: bool, tokens: &Tokens) -> bool {
    let popup_id = Id::unique(BLENDER_TUNE_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let tune_resp = paint_dropdown_pill(
        ui,
        DropdownSpec { label: "Tune", icon: None, max_width: 58.0, active: open, enabled: visual_editing, text_color: tokens.text },
        tokens,
    );
    tune_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_editing, "Tune blender"));
    let tune_resp = attach_tooltip(tune_resp, "Adjust Blender strength, blur, radius, color rate, and all-layers sampling", visual_editing);
    remember(ui, "world.blender.tune", &tune_resp);

    let mut changed = false;
    let mut shown = false;
    if visual_editing {
        Popup::from_toggle_button_response(&tune_resp)
            .id(popup_id)
            .align(RectAlign::BOTTOM_START)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame(ui, Margin::same(10), tokens))
            .show(|ui| {
                shown = true;
                ui.set_min_width(214.0);
                ui.spacing_mut().item_spacing = vec2(6.0, 5.0);
                let mode_name = match smudge.mode {
                    SmudgeMode::Blur => "Blur",
                    SmudgeMode::Dulling => "Dulling",
                    SmudgeMode::Smearing => "Smearing",
                };
                ui.add(egui::Label::new(RichText::new(format!("Mode: {mode_name}")).color(tokens.text_dim).size(11.5)).selectable(false));
                changed |= tune_percent_row(ui, "Strength", &mut smudge.smudge_length, 0.5, "world.blender.strength", tokens);
                let mut blur = smudge.effective_blur_strength();
                if tune_percent_row(ui, "Blur", &mut blur, 0.0, "world.blender.blurStrength", tokens) {
                    smudge.blur_strength = Some(blur);
                    changed = true;
                }
                changed |= tune_percent_row(ui, "Radius", &mut smudge.smudge_radius, 0.5, "world.blender.radius", tokens);
                changed |= tune_percent_row(ui, "Color", &mut smudge.color_rate, 0.0, "world.blender.colorRate", tokens);
                let all_resp =
                    widgets::checkbox(ui, &mut smudge.sample_all_layers, "All layers").on_hover_text("Sample colors from all visible layers when blending");
                remember(ui, "world.blender.allLayers", &all_resp);
                changed |= all_resp.changed();
            });
    } else {
        Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_rects(ui.ctx(), BLENDER_TUNE_CONTROL_IDS.iter().copied());
    }
    changed
}

fn tune_percent_row(ui: &mut Ui, label: &'static str, value: &mut f32, reset: f32, control_id: &str, tokens: &Tokens) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (lr, _) = ui.allocate_exact_size(vec2(54.0, 20.0), Sense::hover());
        ui.painter().text(lr.left_center(), Align2::LEFT_CENTER, label, FontId::proportional(11.5), tokens.text_dim);
        let spec = SliderSpec { label, min: 0.0, max: 1.0, curve: None, reset: Some(reset), wheel_step: Some(0.02), enabled: true };
        let s_resp = paint_horizontal_slider(ui, ui.scope_id().with(("world-tune", label)), 90.0, value, spec, tokens);
        let mut pct = value.clamp(0.0, 1.0) * 100.0;
        let d_resp = widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 44.0, 20.0).accessible_name(format!("{label} value"));
        if d_resp.changed() {
            *value = (pct / 100.0).clamp(0.0, 1.0);
        }
        changed = s_resp.changed() || d_resp.changed();
        remember(ui, control_id, &s_resp.union(d_resp));
    });
    changed
}

fn line_options_row(app: &mut PhotocraftApp, ui: &mut Ui, slider_w: f32, state: ButtonState, studio: bool, tokens: &Tokens) {
    let (idle, visual_editing) = (state.selected, state.enabled);
    let mut opts = app.ui.world.line;
    opts.sanitize();
    let before = opts;
    let size_changed = size_control_with(
        ui,
        if studio { "world-studio-line-size" } else { "world-simple-line-size" },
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

    if studio {
        line_style_popover(ui, &mut opts, visual_editing, true, tokens);
        line_arrows_popover(ui, &mut opts, visual_editing, tokens);
    } else {
        Popup::close_id(ui.ctx(), Id::unique(LINE_ARROWS_POPUP_ID));
        forget_rect(ui.ctx(), "world.line.arrows");
        line_style_popover(ui, &mut opts, visual_editing, false, tokens);
    }

    widgets::vline(ui, 18.0);
    let locked = app.ui.world.tools.lock_width;
    let toggled = paint_lock_width_toggle(ui, locked, visual_editing, tokens);
    if idle {
        opts.sanitize();
        if opts != before {
            app.ui.world.line = opts;
            app.ui.world.message = None;
        }
    }
    sync_line_lock_width(app, idle, if toggled { !locked } else { locked }, toggled, size_changed);
}

fn line_style_popover(ui: &mut Ui, opts: &mut WorldLineOptions, visual_editing: bool, studio: bool, tokens: &Tokens) {
    let popup_id = Id::unique(LINE_STYLE_POPUP_ID);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    let resp = if studio {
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
        attach_tooltip(r, "Choose line pattern (Solid, Dashed, Dotted) and endpoint caps", visual_editing)
    } else {
        let r = paint_icon_button(
            ui,
            vec2(26.0, CONTROL_HEIGHT),
            "settings",
            14.0,
            ButtonState { selected: open || opts.has_custom_style(), enabled: visual_editing },
            tokens,
        );
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, visual_editing, "Line options"));
        attach_tooltip(r, "Line pattern, endpoint caps, and arrowheads", visual_editing)
    };
    remember(ui, "world.line.style", &resp);

    let mut shown = false;
    if visual_editing {
        let align = if studio { RectAlign::BOTTOM_START } else { RectAlign::TOP_START };
        Popup::from_toggle_button_response(&resp)
            .id(popup_id)
            .align(align)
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

                if !studio {
                    widgets::hairline(ui);
                    line_arrows_body(ui, opts, tokens);
                }
            });
    } else {
        Popup::close_id(ui.ctx(), popup_id);
    }
    if !shown {
        forget_rects(ui.ctx(), LINE_STYLE_POPUP_IDS.iter().copied());
        if !studio {
            forget_rects(ui.ctx(), LINE_ARROW_POPUP_IDS.iter().copied());
        }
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

fn fill_options_row(app: &mut PhotocraftApp, ui: &mut Ui, visual_editing: bool, studio: bool, tokens: &Tokens) {
    let tol_text = if studio { "Tolerance" } else { "Tol" };
    let tol_label = ui.add(egui::Label::new(RichText::new(tol_text).size(11.5).color(tokens.text_dim)).selectable(false));
    let mut tol_f = f32::from(app.ui.world.fill_tolerance);
    let spec = SliderSpec { label: "Fill tolerance", min: 0.0, max: 255.0, curve: None, reset: Some(32.0), wheel_step: Some(1.0), enabled: visual_editing };
    let s_resp = paint_horizontal_slider(ui, ui.scope_id().with("world-fill-tol"), if studio { 76.0 } else { 70.0 }, &mut tol_f, spec, tokens);
    if s_resp.changed() {
        app.ui.world.fill_tolerance = tol_f.round().clamp(0.0, 255.0) as u8;
    }
    let d_resp = ui
        .add_enabled(visual_editing, egui::DragValue::new(&mut app.ui.world.fill_tolerance).range(0..=255).speed(1.0))
        .labelled_by(tol_label.id)
        .accessible_name("Fill tolerance value");
    remember(ui, "world.fill.tolerance", &s_resp.union(d_resp));

    widgets::vline(ui, 18.0);
    let exp_text = if studio { "Expand" } else { "Exp" };
    let exp_label = ui
        .add(egui::Label::new(RichText::new(exp_text).size(11.5).color(tokens.text_dim)).selectable(false))
        .on_hover_text("Expand fill under anti-aliased outlines (0-2 px)");
    let exp_resp = ui
        .add_enabled(visual_editing, egui::DragValue::new(&mut app.ui.world.fill_expand).range(0..=2).speed(0.1).suffix(" px"))
        .labelled_by(exp_label.id)
        .accessible_name("Fill expand pixels");
    remember(ui, "world.fill.expand", &exp_resp);

    if studio {
        widgets::vline(ui, 18.0);
        let aa_resp = ui
            .add_enabled_ui(visual_editing, |ui| widgets::checkbox(ui, &mut app.ui.world.fill_anti_alias, "AA"))
            .inner
            .on_hover_text("Anti-alias: smooth fill edges");
        remember(ui, "world.fill.antiAlias", &aa_resp);
    }

    widgets::vline(ui, 18.0);
    let all_resp = ui
        .add_enabled_ui(visual_editing, |ui| widgets::checkbox(ui, &mut app.ui.world.fill_all_layers, "All layers"))
        .inner
        .on_hover_text("Use visible lines from all layers as fill boundaries");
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

fn f5_settings_button(app: &mut PhotocraftApp, ui: &mut Ui, idle: bool, visual_editing: bool, tokens: &Tokens) {
    let open = app.ui.panels.brush_settings;
    let resp = paint_pill_button(ui, "F5", open, visual_editing, tokens);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, visual_editing, open, "Brush Settings"));
    let resp = attach_tooltip(resp, "Open Brush Settings (F5)", visual_editing);
    remember(ui, "world.brush.settings", &resp);
    if visual_editing && resp.clicked() && idle {
        app.ui.panels.brush_settings = !open;
    }
}

fn size_control(ui: &mut Ui, id_salt: &'static str, slider_w: f32, brush_size: &mut f32, visual_editing: bool, tokens: &Tokens) -> bool {
    size_control_with(ui, id_salt, slider_w, brush_size, ("Brush size", "Brush size value", DEFAULT_BRUSH_SIZE), visual_editing, tokens)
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
    let (label, value_name, reset) = meta;
    ui.add(egui::Label::new(RichText::new("Size").size(11.5).color(tokens.text_dim)).selectable(false));
    let mut slider_val = size.clamp(1.0, SLIDER_MAX_BRUSH_SIZE);
    let spec = SliderSpec { label, min: 1.0, max: SLIDER_MAX_BRUSH_SIZE, curve: Some(3.0), reset: Some(reset), wheel_step: Some(1.0), enabled: visual_editing };
    let slider_resp = paint_horizontal_slider(ui, ui.scope_id().with(id_salt), slider_w, &mut slider_val, spec, tokens);
    if slider_resp.changed() {
        *size = slider_val;
    }
    let value_resp =
        ui.add_enabled_ui(visual_editing, |ui| widgets::compact_value_field(ui, size, 1.0..=MAX_BRUSH_SIZE, "", 46.0, 22.0).accessible_name(value_name)).inner;
    ui.add(egui::Label::new(RichText::new("px").size(11.0).color(tokens.text_dim)).selectable(false));
    let changed = slider_resp.changed() || value_resp.changed();
    remember(ui, "world.width", &slider_resp.union(value_resp));
    changed
}

fn percent_field(ui: &mut Ui, value: &mut f32, control_id: &str, name: &str, visual_editing: bool) {
    // Keep fractional percent intact while scrubbing (`compact_value_field` uses `speed = 0.5`),
    // otherwise 1 px/frame drags round right back to the previous integer every frame.
    let mut pct = value.clamp(0.0, 1.0) * 100.0;
    let resp = ui.add_enabled_ui(visual_editing, |ui| widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 44.0, 22.0).accessible_name(name)).inner;
    if resp.changed() {
        *value = (pct / 100.0).clamp(0.0, 1.0);
    }
    remember(ui, control_id, &resp);
}

fn paint_lock_width_toggle(ui: &mut Ui, locked: bool, enabled: bool, tokens: &Tokens) -> bool {
    let size = vec2(72.0, CONTROL_HEIGHT);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let label = if locked { "Canvas" } else { "Screen" };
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
        let icon_rect = Rect::from_min_size(pos2(rect.left() + 6.0, rect.top()), vec2(12.0, rect.height()));
        icons::paint(ui, icon_rect, if locked { "lock" } else { "lock-open" }, 11.5, ink);
        ui.painter().text(pos2(icon_rect.right() + 4.0, rect.center().y), Align2::LEFT_CENTER, label, FontId::proportional(11.0), ink);
    }
    let tip = if locked {
        "Canvas width lock: stroke stays fixed in canvas coordinates while zooming. Click for Screen width."
    } else {
        "Screen width: stroke stays the same size on screen while zooming. Click to lock to Canvas width."
    };
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, locked, label));
    let resp = attach_tooltip(resp, tip, enabled);
    remember(ui, "world.brush.lockWidth", &resp);
    remember(ui, "world.lockWidth", &resp);
    enabled && resp.clicked()
}

fn commit_world_brush(app: &mut PhotocraftApp, ctx: &Context, before: &photocraft_paint::BrushSettings, brush: &photocraft_paint::BrushSettings, idle: bool) {
    if idle {
        if before != brush {
            app.ui.world.message = None;
        }
        crate::brush_panel::commit_gesture(app, ctx, before, brush);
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

            let zoom_resp = ui
                .add(egui::Label::new(RichText::new(&snap.scale_label).size(11.5).color(tokens.text)).sense(Sense::hover()).selectable(false))
                .on_hover_text(format!("{UNBOUNDED_CANVAS_LABEL} - deep-zoom canvas without fixed pixel dimensions"));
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
    let tip =
        format!("Active layer: {layer_name} ({short_label} of 8){}{}", if locked { " - locked" } else { "" }, if active_hidden { " - hidden" } else { "" });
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
    ui.set_min_width(214.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.horizontal(|ui| {
        ui.add(egui::Label::new(RichText::new("Layers (8)").strong().size(11.5).color(tokens.text)).selectable(false));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.small_button("Open panel").clicked() {
                app.ui.world.active_drawer = WorldDockTab::Layers;
                set_right_dock_visible(app, true);
                ui.close();
            }
        });
    });
    widgets::hairline(ui);
    let mut select_layer: Option<u8> = None;
    let mut toggle_hidden: Option<(u8, bool)> = None;
    for &layer_id in snap.layer_order.iter().rev() {
        let Some(entry) = snap.layers.get(usize::from(layer_id)) else { continue };
        let flags =
            LayerRowFlags { layer_id, active: layer_id == snap.active_layer, hidden: is_layer_hidden(snap.hidden_mask, layer_id), enabled: visual_idle };
        let out = paint_hud_layer_row(ui, entry, flags, tokens);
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
        }
    } else {
        forget_rect(ui.ctx(), "world.hiddenLayersBadge");
    }
    if !app.ui.world.unfinished() {
        if let Some((layer_id, hidden)) = toggle_hidden {
            run(app, "komaphone.world.setLayerHidden", json!({"layer": layer_id, "hidden": hidden}));
        } else if let Some(layer_id) = select_layer {
            run(app, "komaphone.world.setActiveLayer", json!({"layer": layer_id}));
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

fn paint_hud_layer_row(ui: &mut Ui, entry: &WorldLayer, flags: LayerRowFlags, tokens: &Tokens) -> LayerRowOutput {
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

        let lock_w = if entry.locked { 16.0 } else { 0.0 };
        let text_w = (body_rect.width() - lock_w - 4.0).max(16.0);
        let text_color = if let Some((fg, meta, _)) = active_colors {
            if flags.hidden { meta } else { fg }
        } else if flags.hidden {
            tokens.text_faint
        } else {
            tokens.text_dim
        };
        let font = if flags.active { theme::semibold(11.5) } else { FontId::proportional(11.5) };
        let galley = crate::tab_strip::elided(ui, &entry.name, font, text_color, text_w);
        ui.painter().galley(pos2(body_rect.left(), row_rect.center().y - galley.size().y * 0.5), galley, text_color);
        if entry.locked {
            let lock_tint = active_colors.map_or(tokens.warning, |(_, _, lock_active)| lock_active);
            let lock_rect = Rect::from_min_size(pos2(body_rect.right() - 16.0, row_rect.center().y - 6.0), vec2(12.0, 12.0));
            icons::paint(ui, lock_rect, "lock", 11.0, lock_tint);
        }
    }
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

fn transport_pill(
    app: &mut PhotocraftApp,
    ctx: &Context,
    canvas_rect: Rect,
    transport: &ActiveTransport,
    simple_rect: Option<Rect>,
    spatial_rect: Rect,
) -> Rect {
    let default_w: f32 = match transport {
        ActiveTransport::Review(_) => 440.0,
        ActiveTransport::Tour { .. } => 330.0,
        ActiveTransport::Flight(_) => 230.0,
    };
    let est_w = ctx.data(|d| d.get_temp::<f32>(Id::unique(TRANSPORT_WIDTH_ID))).unwrap_or(default_w).max(default_w);
    let cx = canvas_rect.center().x;
    let half = est_w * 0.5 + 8.0;
    let collides_left = simple_rect.is_some_and(|r| r.right() > cx - half);
    let collides_right = spatial_rect.left() < cx + half;
    let bottom_y = if collides_left || collides_right {
        let lowest = simple_rect.map_or(spatial_rect.top(), |r| r.top().min(spatial_rect.top()));
        (lowest - 8.0).max(canvas_rect.top() + 52.0)
    } else {
        canvas_rect.bottom() - 10.0
    };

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
    let can_ctl = visual_idle && app.session.is_enabled("komaphone.world.review.control");
    let can_step = can_ctl && has_full_history;
    let play_resp = paint_icon_button(
        ui,
        vec2(24.0, 24.0),
        if interval.playing { "pause" } else { "play" },
        12.0,
        ButtonState { selected: false, enabled: can_step },
        tokens,
    );
    let play_tip = if !has_full_history {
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

    let mut pos = interval.position;
    let scrub_resp = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = 96.0;
            ui.add_enabled(visual_idle && has_full_history, egui::Slider::new(&mut pos, interval.start_exclusive..=interval.end_inclusive).show_value(false))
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

    let done = interval.position.saturating_sub(interval.start_exclusive);
    let total = interval.end_inclusive.saturating_sub(interval.start_exclusive);
    ui.add(egui::Label::new(RichText::new(format!("{done}/{total}")).font(theme::mono(10.5)).color(tokens.text_dim)).selectable(false));

    let speed_label = format_speed(interval.speed);
    let speed_resp = paint_pill_button(ui, &speed_label, false, can_step, tokens);
    let speed_resp = attach_tooltip(speed_resp, "Cycle playback speed", can_step);
    remember(ui, "world.transport.speed", &speed_resp);
    if !dock_visible {
        remember(ui, "world.review.speed", &speed_resp);
    }
    if can_step && speed_resp.clicked() && idle {
        let next = next_review_speed(interval.speed);
        run(app, "komaphone.world.review.control", json!({"state": if interval.playing { "play" } else { "pause" }, "speed": next}));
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

#[derive(Clone, Copy)]
struct TourMeta<'a> {
    name: &'a str,
    playback: &'a TourPlayback,
    duration_ms: u64,
    dock_visible: bool,
}

fn transport_tour_row(app: &mut PhotocraftApp, ui: &mut Ui, meta: TourMeta<'_>, state: ButtonState, tokens: &Tokens) {
    forget_rects(ui.ctx(), ["world.transport.speed", "world.transport.markSeen"]);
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
            btn.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !disable, "Show Layers, Colors & World panel"));
            let btn = attach_tooltip(btn, "Show Layers, Colors & World panel", !disable);
            remember(ui, "world.sidebar.toggle", &btn);
            if btn.clicked() {
                set_right_dock_visible(app, true);
            }
        });
    mark_obscured(app, resp.response.rect);
}

fn transient_toast(app: &mut PhotocraftApp, ctx: &Context, bounds: Rect, bottom_y: f32) {
    let status_text = full_status_text(app);
    let candidate = match (app.ui.world.message.as_deref(), app.session.worlds.error.as_deref()) {
        (Some(msg), _) if !msg.is_empty() && msg != status_text.as_str() => Some((msg.to_owned(), true)),
        (_, Some(err)) if !err.is_empty() && err != status_text.as_str() => Some((err.to_owned(), false)),
        _ => None,
    };
    let dismissed_key = Id::unique(TOAST_DISMISSED_ID);
    let Some((text, is_local_notice)) = candidate else {
        ctx.data_mut(|d| d.remove::<String>(dismissed_key));
        forget_rects(ctx, ["world.toast", "world.toast.dismiss"]);
        return;
    };
    if !is_local_notice {
        let dismissed = ctx.data(|d| d.get_temp::<String>(dismissed_key));
        if dismissed.as_deref() == Some(text.as_str()) {
            forget_rects(ctx, ["world.toast", "world.toast.dismiss"]);
            return;
        }
    }

    let tokens = Tokens::get(ctx);
    let accent = if is_local_notice { tokens.warning } else { tokens.danger };
    let icon_name = if is_local_notice { "info" } else { "triangle-alert" };
    let max_w = (bounds.width() - 48.0).clamp(180.0, 560.0);
    let text_max_w = (max_w - 60.0).max(80.0);
    let frame =
        Frame::NONE.fill(tokens.card).stroke(Stroke::new(1.0, accent)).corner_radius(CornerRadius::same(CONTROL_RADIUS)).inner_margin(Margin::symmetric(8, 5));
    let mut dismiss = false;
    let resp = Area::new(Id::unique("world-toast"))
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
                    if x_resp.clicked() {
                        dismiss = true;
                    }
                });
            });
            remember(ui, "world.toast", &framed.response);
        });
    mark_obscured(app, resp.response.rect);
    if dismiss {
        if is_local_notice {
            app.ui.world.message = None;
        } else {
            ctx.data_mut(|d| d.insert_temp::<String>(dismissed_key, text));
        }
    }
}

// ------------------------------------------------------------------ 4. Disconnected / Empty State

/// Centered Krita-matte sign-in card (when disconnected) or empty-canvas chooser (when connected with no active canvas).
pub(super) fn disconnected_or_empty_state(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    if !app.session.worlds.connected() {
        forget_rect(ui.ctx(), "world.empty.gallery");
        if !app.ui.world.canvas_gallery_open {
            forget_rects(ui.ctx(), ["world.name", "komaphone.world.create", "world.local"]);
        }
        disconnected_card(app, ui, &tokens);
    } else {
        forget_rects(ui.ctx(), ["world.disconnected.signIn", "world.disconnected.localCanvases"]);
        empty_canvas_card(app, ui, &tokens);
    }
}

fn disconnected_card(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let primary_stroke = if tokens.bevel { tokens.field_border } else { tokens.primary_bg };
    let visual_enabled = !app.ui.world.has_stranded_draft();
    centered_card(ui, 420.0, 216.0, tokens, |ui, inner_w| {
        ui.add(egui::Label::new(RichText::new("Sign in to open Shared Canvases").size(17.0).strong().color(tokens.text)).wrap().selectable(false));
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Sign in with Google to create or collaborate on shared deep-zoom canvases. Your Local Infinite Canvases remain available offline anytime.",
                )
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
        let local_resp = ui.add_enabled(
            visual_enabled,
            egui::Button::new(RichText::new("Open Local Infinite Canvases (offline)").color(tokens.text))
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.field_border))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .min_size(vec2(inner_w, 30.0)),
        );
        remember(ui, "world.disconnected.localCanvases", &local_resp);
        if local_resp.clicked() && !app.ui.world.unfinished() {
            app.ui.world.open = false;
            crate::komaphone_canvas::open(app);
        }
    });
}

fn empty_canvas_card(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let primary_stroke = if tokens.bevel { tokens.field_border } else { tokens.primary_bg };
    let visual_enabled = !app.ui.world.has_stranded_draft();
    centered_card(ui, 440.0, 248.0, tokens, |ui, inner_w| {
        ui.add(egui::Label::new(RichText::new("Choose or create a Shared Canvas").size(17.0).strong().color(tokens.text)).wrap().selectable(false));
        ui.add(
            egui::Label::new(RichText::new("Open an existing canvas, start a new one with friends, or accept an invitation.").color(tokens.text_dim))
                .wrap()
                .selectable(false),
        );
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
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let btn_w = 104.0;
            let input_w = (inner_w - btn_w - 6.0).max(100.0);
            let input_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.world.name).desired_width(input_w).hint_text("New canvas name"));
            if !app.ui.world.canvas_gallery_open {
                remember(ui, "world.name", &input_resp);
            }
            if input_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                submit_create = true;
            }
            let create_resp = ui.add_enabled(
                visual_enabled,
                egui::Button::new(RichText::new("Create canvas").color(tokens.text))
                    .fill(tokens.field)
                    .stroke(Stroke::new(1.0, tokens.field_border))
                    .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                    .min_size(vec2(btn_w, 26.0)),
            );
            if !app.ui.world.canvas_gallery_open {
                remember(ui, "komaphone.world.create", &create_resp);
            }
            if create_resp.clicked() {
                submit_create = true;
            }
        });
        if submit_create && visual_enabled {
            create_canvas(app);
        }
        let local_resp = ui.add_enabled(
            visual_enabled,
            egui::Button::new(RichText::new("Local Infinite Canvases").color(tokens.text))
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.field_border))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .min_size(vec2(inner_w, 28.0)),
        );
        if !app.ui.world.canvas_gallery_open {
            remember(ui, "world.local", &local_resp);
        }
        if local_resp.clicked() && !app.ui.world.unfinished() {
            app.ui.world.open = false;
            crate::komaphone_canvas::open(app);
        }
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
    app.ui.world.message = None;
    match app.run("komaphone.world.create", json!({"name": app.ui.world.name})) {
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
            "world.unseenBadge",
            "world.peers",
            "world.share",
            "world.peerLabels",
            "world.sync.retry",
            "world.sync.copyRetained",
            "world.toast",
            "world.toast.dismiss",
            "world.disconnected.signIn",
            "world.disconnected.localCanvases",
            "world.empty.gallery",
            "world.name",
            "world.local",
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
    forget_rects(ctx, TRANSPORT_IDS.iter().copied());
    forget_blender_controls(ctx);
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
            "world.dock.tab.layers",
            "world.dock.tab.colors",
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
}

fn forget_blender_controls(ctx: &Context) {
    forget_rects(ctx, BLENDER_PRESET_BUTTONS.iter().map(|(_, id, _)| *id));
    forget_rect(ctx, "world.blender.tune");
    forget_rects(ctx, BLENDER_TUNE_CONTROL_IDS.iter().copied());
    Popup::close_id(ctx, Id::unique(BLENDER_TUNE_POPUP_ID));
}

fn forget_line_controls(ctx: &Context) {
    forget_rects(ctx, LINE_BUTTON_IDS.iter().copied());
    forget_rects(ctx, LINE_STYLE_POPUP_IDS.iter().copied());
    forget_rects(ctx, LINE_ARROW_POPUP_IDS.iter().copied());
    Popup::close_id(ctx, Id::unique(LINE_STYLE_POPUP_ID));
    Popup::close_id(ctx, Id::unique(LINE_ARROWS_POPUP_ID));
}

// ------------------------------------------------------------------ 6. State Snapshot Helpers

fn snapshot_active_hud(app: &PhotocraftApp) -> Option<HudSnapshot> {
    if !app.session.worlds.connected() {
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
    if !app.session.worlds.connected() {
        return 0;
    }
    let Some(active) = app.session.worlds.active.as_ref() else { return 0 };
    let Some(review) = active.viewer.review.as_ref() else { return 0 };
    if review.interval.is_some() {
        return 0;
    }
    active.canonical.revision.saturating_sub(review.reviewed_revision)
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

fn avatar_color(profile: scene::OwnerId) -> Color32 {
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

fn full_status_text(app: &PhotocraftApp) -> String {
    if app.ui.world.has_stranded_draft() {
        "Current stroke has not been saved".into()
    } else if app.ui.world.blender_active {
        "Blending · stroke in progress".into()
    } else if app.ui.world.is_drawing_draft() {
        "Drawing · stroke in progress".into()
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

fn format_speed(speed: f64) -> String {
    let raw = format!("{speed:.2}");
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}x")
}

fn next_review_speed(current: f64) -> f64 {
    REVIEW_SPEEDS.iter().copied().find(|&s| s > current + 0.01).unwrap_or(0.25)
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
    use super::PEER_AVATAR_PALETTE;
    use egui::Color32;

    #[test]
    fn peer_avatar_palette_meets_wcag_aa_against_white() {
        assert_eq!(PEER_AVATAR_PALETTE.len(), 6);
        for (idx, color) in PEER_AVATAR_PALETTE.into_iter().enumerate() {
            let ratio = crate::theme::contrast_ratio(color, Color32::WHITE);
            assert!(ratio >= 4.5, "PEER_AVATAR_PALETTE[{idx}] {color:?} contrast {ratio:.2} < 4.5 against white");
        }
    }
}
