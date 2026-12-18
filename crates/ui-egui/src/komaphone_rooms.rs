//! Full-window private Party Game lobby and presentation. All room mutations use the engine
//! command seam. Styled in Krita 5's matte neutral grammar via [`theme::Tokens`].
use crate::komaphone_account::{DEFAULT_ENDPOINT, sanitize_endpoint_display, semantic_emerald};
use crate::komaphone_workspace::{forget_rect, forget_rects, remember};
use crate::{
    PhotocraftApp,
    theme::{Tokens, contrast_ratio},
};
use egui::{Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Margin, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use photocraft_engine::party::room::{MemberView, PauseReason, Phase, RoomView};
use photocraft_engine::party::{MAX_PLAYERS, Mode, ParticipantId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const CARD_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const MAX_CONTENT_WIDTH: f32 = 1040.0;

const LOBBY_CONTROL_IDS: &[&str] = &[
    "rooms.home",
    "rooms.workroom",
    "rooms.returnToGame",
    "workspace.return",
    "rooms.join.link",
    "rooms.join.linkSubmit",
    "rooms.invite.copyLink",
    "rooms.mode.animation",
    "rooms.mode.corpse",
    "rooms.kick.confirm",
    "rooms.kick.cancel",
    "rooms.removed.dismiss",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevealPendingAction {
    Timelapse,
    Export,
    Remix,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomUi {
    pub open: bool,
    pub endpoint: String,
    pub display_name: String,
    #[serde(skip)]
    pub admission: String,
    pub advanced_connection: bool,
    pub corpse: bool,
    pub rotations: u8,
    pub timed: bool,
    pub minutes: u16,
    pub animation: crate::komaphone_animation::AnimationUi,
    pub corpse_view: crate::komaphone_corpse::CorpseUi,
    pub note: String,
    #[serde(skip)]
    pub note_assignment: Option<photocraft_engine::party::AssignmentId>,
    #[serde(skip)]
    pub note_scope: Option<(Option<String>, photocraft_engine::party::RoomId)>,
    #[serde(skip)]
    pub note_ack: String,
    pub view_reveal: bool,
    #[serde(skip)]
    pub restored_reveal: Option<photocraft_engine::party::GameId>,
    #[serde(skip)]
    pub announced_reveal: Option<photocraft_engine::party::GameId>,
    #[serde(skip)]
    pub last_reveal_save_time: f64,
    #[serde(skip)]
    pub requested_notes: Option<(photocraft_engine::party::RoomId, photocraft_engine::party::GameId, u64)>,
    #[serde(skip)]
    pub auto_opened_assignment: Option<photocraft_engine::party::AssignmentId>,
    #[serde(skip)]
    pub pending_round_guard: Option<photocraft_engine::party::AssignmentId>,
    #[serde(skip)]
    pub round_cue: Option<(u8, f64)>,
    #[serde(skip)]
    pub pending_submit: Option<photocraft_engine::party::AssignmentId>,
    #[serde(skip)]
    pub ref_drawer_open: bool,
    #[serde(skip)]
    pub reveal_pending_action: Option<RevealPendingAction>,
    #[serde(skip)]
    pub reveal_timelapse_active: bool,
    #[serde(skip)]
    pub reveal_part_replay_index: u8,
    #[serde(skip)]
    pub join_link: String,
    #[serde(skip)]
    pub pending_room_invite: Option<crate::file_open::DeepLinkRoom>,
    /// Participant awaiting inline 2-step kick confirmation in the Party Lobby.
    #[serde(skip)]
    pub pending_kick: Option<photocraft_engine::party::ParticipantId>,
    /// Room ID that `pending_kick` was opened in, so room switches clear it.
    #[serde(skip)]
    pub pending_kick_room: Option<photocraft_engine::party::RoomId>,
    /// True while the user was viewing an active party screen (lobby/drawing/waiting/reveal),
    /// so being kicked transitions them cleanly to the Party Lobby notice instead of stranding.
    #[serde(skip)]
    pub was_in_party_view: bool,
    /// Prevents repeatedly re-opening the Party Lobby once a kicked notice has been handled.
    #[serde(skip)]
    pub handled_removed_notice: bool,
}

impl std::fmt::Debug for RoomUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoomUi")
            .field("open", &self.open)
            .field("admission", &"<redacted>")
            .field("join_link", &"<redacted>")
            .field("pending_room_invite", &self.pending_room_invite)
            .finish_non_exhaustive()
    }
}

impl Default for RoomUi {
    fn default() -> Self {
        Self {
            open: false,
            endpoint: DEFAULT_ENDPOINT.into(),
            display_name: String::new(),
            admission: String::new(),
            advanced_connection: false,
            corpse: false,
            rotations: 2,
            timed: false,
            minutes: 5,
            animation: Default::default(),
            corpse_view: Default::default(),
            note: String::new(),
            note_assignment: None,
            note_scope: None,
            note_ack: String::new(),
            view_reveal: true,
            restored_reveal: None,
            announced_reveal: None,
            last_reveal_save_time: 0.0,
            requested_notes: None,
            auto_opened_assignment: None,
            pending_round_guard: None,
            round_cue: None,
            pending_submit: None,
            ref_drawer_open: false,
            reveal_pending_action: None,
            reveal_timelapse_active: false,
            reveal_part_replay_index: 0,
            join_link: String::new(),
            pending_room_invite: None,
            pending_kick: None,
            pending_kick_room: None,
            was_in_party_view: false,
            handled_removed_notice: false,
        }
    }
}

/// Whether the full-window Party Game lobby currently owns the Komaphone window.
pub fn is_lobby_active(app: &PhotocraftApp) -> bool {
    app.ui.komaphone.enabled && app.ui.rooms.open && !app.ui.world.open && !app.ui.canvas.open
}

/// Format a shareable `komaphone://room/...` invite URI, omitting the default hosted endpoint.
pub fn format_room_invite_uri(room_id: &str, secret: &str, endpoint: Option<&str>) -> String {
    let base = format!("komaphone://room/{room_id}?invite={secret}");
    match endpoint.map(str::trim).filter(|ep| !ep.is_empty() && *ep != DEFAULT_ENDPOINT) {
        Some(ep) => format!("{base}&endpoint={}", crate::file_open::encode_uri_component_simple(ep)),
        None => base,
    }
}

fn tracked_kick_ids_key() -> egui::Id {
    egui::Id::unique("komaphone-rooms-kick-control-ids")
}

fn forget_kick_controls(ctx: &egui::Context) {
    let previous = ctx.data_mut(|data| data.remove_temp::<Vec<String>>(tracked_kick_ids_key())).unwrap_or_default();
    for id in previous {
        forget_rect(ctx, &id);
    }
    forget_rects(ctx, ["rooms.kick.confirm", "rooms.kick.cancel"]);
}

/// Clear any stale hit-rects from Party Game lobby controls when leaving the lobby.
pub fn forget_lobby_controls(ctx: &egui::Context) {
    forget_rects(ctx, LOBBY_CONTROL_IDS.iter().copied());
    forget_kick_controls(ctx);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonTone {
    Primary,
    Secondary,
    Emerald,
}

#[derive(Clone)]
struct CopyFeedback {
    message: &'static str,
    until: f64,
}

fn join_link_error_id() -> egui::Id {
    egui::Id::unique("komaphone-rooms-join-link-error")
}

fn copy_feedback_id() -> egui::Id {
    egui::Id::unique("komaphone-rooms-copy-feedback")
}

fn get_join_link_error(ctx: &egui::Context) -> Option<String> {
    ctx.data(|data| data.get_temp::<String>(join_link_error_id()))
}

fn set_join_link_error(ctx: &egui::Context, error: Option<String>) {
    ctx.data_mut(|data| match error {
        Some(msg) => {
            data.insert_temp(join_link_error_id(), msg);
        }
        None => data.remove::<String>(join_link_error_id()),
    });
}

fn set_copy_feedback(ctx: &egui::Context, message: &'static str, now: f64) {
    ctx.data_mut(|data| data.insert_temp(copy_feedback_id(), CopyFeedback { message, until: now + 2.5 }));
}

fn active_copy_feedback(ctx: &egui::Context, now: f64) -> Option<&'static str> {
    let feedback = ctx.data(|data| data.get_temp::<CopyFeedback>(copy_feedback_id()))?;
    if now <= feedback.until {
        let remaining = (feedback.until - now).clamp(0.05, 2.5);
        ctx.request_repaint_after(Duration::from_secs_f64(remaining));
        Some(feedback.message)
    } else {
        ctx.data_mut(|data| data.remove::<CopyFeedback>(copy_feedback_id()));
        None
    }
}

fn sanitize_secret_error(err: String, secrets: &[&str], fallback: &str) -> String {
    if secrets.iter().any(|secret| !secret.is_empty() && err.contains(secret)) { fallback.to_owned() } else { err }
}

fn run(app: &mut PhotocraftApp, id: &str, params: Value) {
    if let Err(error) = app.run(id, params) {
        app.ui.status = error;
    }
}

fn cmd_button(app: &mut PhotocraftApp, ui: &mut Ui, label: &str, id: &str, params: Value, tone: ButtonTone, tokens: &Tokens) {
    let enabled = app.session.is_enabled(id);
    let response = ui.add_enabled(enabled, styled_button_widget_enabled(label, tone, enabled, tokens));
    remember(ui, id, &response);
    if response.clicked() {
        run(app, id, params);
        if id == "komaphone.room.openDraft" {
            crate::komaphone_workspace::open_workroom(app);
        }
    }
}

fn emerald_button_fill(tokens: &Tokens) -> Color32 {
    tokens.success_bg
}

fn emerald_button_text(tokens: &Tokens) -> Color32 {
    tokens.success_text
}

fn disabled_button_widget<'a>(label: &'a str, tokens: &Tokens) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).size(12.5).color(tokens.text_dim))
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.field_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .min_size(vec2(0.0, 28.0))
}

fn styled_button_widget<'a>(label: &'a str, tone: ButtonTone, tokens: &Tokens) -> egui::Button<'a> {
    let (text, fill, border) = match tone {
        ButtonTone::Primary => (RichText::new(label).strong().size(12.5).color(tokens.primary_text), tokens.primary_bg, tokens.primary_bg),
        ButtonTone::Secondary => (RichText::new(label).size(12.5).color(tokens.text), tokens.field, tokens.field_border),
        ButtonTone::Emerald => (RichText::new(label).strong().size(12.5).color(emerald_button_text(tokens)), emerald_button_fill(tokens), tokens.success),
    };
    egui::Button::new(text).fill(fill).stroke(Stroke::new(1.0, border)).corner_radius(CornerRadius::same(CARD_RADIUS)).min_size(vec2(0.0, 28.0))
}

fn styled_button_widget_enabled<'a>(label: &'a str, tone: ButtonTone, enabled: bool, tokens: &Tokens) -> egui::Button<'a> {
    if !enabled && tone != ButtonTone::Secondary { disabled_button_widget(label, tokens) } else { styled_button_widget(label, tone, tokens) }
}

fn primary_button(ui: &mut Ui, label: &str, tokens: &Tokens) -> Response {
    ui.add(styled_button_widget(label, ButtonTone::Primary, tokens))
}

fn secondary_button(ui: &mut Ui, label: &str, tokens: &Tokens) -> Response {
    ui.add(styled_button_widget(label, ButtonTone::Secondary, tokens))
}

fn status_dot(ui: &mut Ui, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
    resp
}

pub(crate) fn kick_confirm_colors(tokens: &Tokens) -> (Color32, Color32, Color32, bool) {
    let white = Color32::WHITE;
    let black = Color32::BLACK;
    let wc = contrast_ratio(white, tokens.danger);
    let bc = contrast_ratio(black, tokens.danger);
    if wc >= 4.5 || bc >= 4.5 {
        let fg = if wc >= bc { white } else { black };
        (tokens.danger, tokens.danger, fg, false)
    } else {
        (tokens.card, tokens.danger, tokens.text, true)
    }
}

struct KickRowState<'a> {
    pending: Option<ParticipantId>,
    enabled: bool,
    disabled_tip: Option<&'a str>,
    seen_ids: Vec<String>,
    confirmed: Option<ParticipantId>,
}

#[derive(Clone, Copy)]
struct MemberRowFlags {
    phase: Phase,
    is_self: bool,
    is_host: bool,
    can_kick: bool,
}

fn kick_controls(ui: &mut Ui, participant: ParticipantId, name: &str, state: &mut KickRowState<'_>, tokens: &Tokens) {
    let kick_enabled = state.enabled;
    let kick_disabled_tip = state.disabled_tip;
    if state.pending == Some(participant) {
        let (fill, border, fg, with_dot) = kick_confirm_colors(tokens);
        let confirm = if with_dot {
            let galley = ui.painter().layout_no_wrap("Confirm".to_owned(), FontId::proportional(11.5), fg);
            let pad_x = 8.0;
            let dot_d = 6.0;
            let gap = 4.0;
            let size = vec2(pad_x * 2.0 + dot_d + gap + galley.size().x, 22.0);
            let (rect, resp) = ui.allocate_exact_size(size, if kick_enabled { Sense::click() } else { Sense::hover() });
            if ui.is_rect_visible(rect) {
                let p = ui.painter();
                p.rect(rect, CornerRadius::same(CARD_RADIUS), fill, Stroke::new(1.5, border), StrokeKind::Inside);
                p.circle_filled(pos2(rect.left() + pad_x + dot_d * 0.5, rect.center().y), 2.8, border);
                p.galley(pos2(rect.left() + pad_x + dot_d + gap, rect.center().y - galley.size().y * 0.5), galley, fg);
            }
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, kick_enabled, "Confirm"));
            if kick_enabled && resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            resp
        } else {
            ui.add_enabled(
                kick_enabled,
                egui::Button::new(RichText::new("Confirm").strong().size(11.5).color(fg))
                    .fill(fill)
                    .stroke(Stroke::new(1.5, border))
                    .corner_radius(CornerRadius::same(CARD_RADIUS))
                    .min_size(vec2(0.0, 22.0)),
            )
        };
        let confirm = if let Some(tip) = kick_disabled_tip.filter(|_| !kick_enabled) {
            confirm.on_disabled_hover_text(tip)
        } else {
            confirm.on_hover_text(format!("Remove {name} from the room"))
        };
        remember(ui, "rooms.kick.confirm", &confirm);
        if confirm.clicked() && kick_enabled {
            state.confirmed = Some(participant);
            state.pending = None;
        }
        let cancel = ui
            .add(
                egui::Button::new(RichText::new("Cancel").size(11.5).color(tokens.text))
                    .fill(tokens.field)
                    .stroke(Stroke::new(1.0, tokens.field_border))
                    .corner_radius(CornerRadius::same(CARD_RADIUS))
                    .min_size(vec2(0.0, 22.0)),
            )
            .on_hover_text("Cancel removing player");
        remember(ui, "rooms.kick.cancel", &cancel);
        if cancel.clicked() {
            state.pending = None;
        }
    } else {
        let control_id = format!("komaphone.room.kick.{}", participant.as_str());
        let label_galley = ui.painter().layout_no_wrap("Kick".to_owned(), FontId::proportional(11.5), Color32::PLACEHOLDER);
        let size = vec2(label_galley.size().x + 14.0, 22.0);
        let (rect, mut resp) = ui.allocate_exact_size(size, if kick_enabled { Sense::click() } else { Sense::hover() });
        if ui.is_rect_visible(rect) {
            let fill = if !kick_enabled {
                tokens.field
            } else if resp.is_pointer_button_down_on() {
                tokens.pressed
            } else if resp.hovered() {
                tokens.hover
            } else {
                tokens.field
            };
            let border = if kick_enabled && resp.hovered() { tokens.danger } else { tokens.field_border };
            let fg = if !kick_enabled {
                tokens.text_dim
            } else if resp.hovered() && contrast_ratio(tokens.danger, fill) >= 4.5 {
                tokens.danger
            } else {
                tokens.text
            };
            ui.painter().rect(rect, CornerRadius::same(CARD_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
            ui.painter().galley(rect.center() - label_galley.size() * 0.5, label_galley, fg);
        }
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, kick_enabled, "Kick"));
        if kick_enabled && resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        resp = if let Some(tip) = kick_disabled_tip.filter(|_| !kick_enabled) {
            resp.on_disabled_hover_text(tip)
        } else {
            resp.on_hover_text(format!("Remove {name} from the room"))
        };
        remember(ui, &control_id, &resp);
        state.seen_ids.push(control_id);
        if resp.clicked() && kick_enabled {
            state.pending = Some(participant);
        }
    }
}

fn matte_card(ui: &mut Ui, width: f32, min_height: f32, border: Color32, tokens: &Tokens, content: impl FnOnce(&mut Ui, f32)) {
    let pad_x = 16.0;
    let pad_y = 14.0;
    let inner_w = (width - pad_x * 2.0).max(1.0);
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(pad_x as i8, pad_y as i8))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            if min_height > pad_y * 2.0 {
                ui.set_min_height(min_height - pad_y * 2.0);
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                content(ui, inner_w);
            });
        });
}

fn badge_chip(ui: &mut Ui, label: &str, fill: Color32, border: Color32, text_color: Color32, dot: Option<Color32>) {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(11.0), text_color);
    let pad_x = 7.0;
    let dot_d = 6.0;
    let gap = 5.0;
    let dot_extra = if dot.is_some() { dot_d + gap } else { 0.0 };
    let size = vec2(pad_x * 2.0 + dot_extra + galley.size().x, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let mut x = rect.left() + pad_x;
        if let Some(color) = dot {
            p.circle_filled(pos2(x + dot_d * 0.5, rect.center().y), 2.8, color);
            x += dot_d + gap;
        }
        p.galley(pos2(x, rect.center().y - galley.size().y * 0.5), galley, text_color);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), label));
}

/// Dedicated 48 px custom-titlebar-integrated Party Game top bar matching `komaphone_home::top_bar`.
pub fn top_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    egui::Panel::top("komaphone-rooms-header")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), 48.0))
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(Margin::symmetric(12, 0)))
        .show(ui, |ui| {
            let full = ui.max_rect();
            crate::zoom_field::set_title_bar_rect(ui.ctx(), full);
            ui.painter().hline(full.x_range(), full.bottom() - 0.5, Stroke::new(1.0, tokens.separator));

            let left_end = ui
                .horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if caption_left > 0.0 {
                        ui.add_space(caption_left);
                    }
                    let home_btn =
                        crate::komaphone_workspace::home_back_button(ui, true).on_hover_text("Return to Komaphone Home without closing open drawings");
                    remember(ui, "rooms.home", &home_btn);
                    if home_btn.clicked() {
                        crate::komaphone_workspace::open_home(app);
                    }
                    ui.label(RichText::new("Party Game").strong().size(15.0).color(tokens.text));
                    ui.add_space(4.0);
                    let in_active_round = app.session.rooms.status.room.as_ref().is_some_and(|room| matches!(room.phase, Phase::Drawing | Phase::Transfer));
                    let (back_label, back_tip) = if in_active_round {
                        ("Return to game", "Return to your active party game round")
                    } else {
                        ("Solo Drawing", "Return to Solo Drawing with your open drawings")
                    };
                    let solo_btn = secondary_button(ui, back_label, &tokens).on_hover_text(back_tip);
                    remember(ui, "workspace.return", &solo_btn);
                    remember(ui, "rooms.workroom", &solo_btn);
                    if solo_btn.clicked() {
                        crate::komaphone_workspace::open_workroom(app);
                    }
                    ui.cursor().left()
                })
                .inner;

            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 8.0 } else { full.right() };
            let right_rect = Rect::from_min_max(pos2(left_end.min(right_edge), full.top()), pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
            right_ui.spacing_mut().item_spacing.x = 8.0;
            crate::komaphone_account::pill(app, &mut right_ui);
            let right_start = right_ui.cursor().right();

            let drag_l = (left_end + 6.0).min(right_start);
            let drag_r = (right_start - 6.0).max(drag_l);
            let drag_rect = Rect::from_x_y_ranges(drag_l..=drag_r, full.y_range());
            ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), drag_rect));
            if drag_rect.width() > 4.0 {
                let drag_resp = ui.interact(drag_rect, egui::Id::unique("komaphone-rooms-drag"), Sense::click_and_drag());
                if drag_resp.drag_started() && app.custom_titlebar {
                    crate::titlebar::start_os_move(ui.ctx());
                }
                if drag_resp.double_clicked() && app.custom_titlebar {
                    let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
            }
            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
}

/// Full-window centered Krita-matte Party Game lobby body (scroll-safe for narrow viewports).
pub fn show(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let bg = ui.max_rect();
    ui.painter().rect_filled(bg, 0.0, tokens.canvas);

    egui::ScrollArea::vertical().id_salt("komaphone-rooms-scroll").auto_shrink([false, false]).show(ui, |ui| {
        let avail_w = ui.available_width().max(1.0);
        let pad_x = if avail_w >= 860.0 { 24.0 } else { 12.0 };
        let content_w = (avail_w - pad_x * 2.0).clamp(1.0, MAX_CONTENT_WIDTH);
        let side_pad = ((avail_w - content_w) * 0.5).max(0.0);
        let top_pad = if avail_w >= 1400.0 {
            28.0
        } else if avail_w >= 1000.0 {
            18.0
        } else {
            12.0
        };

        ui.add_space(top_pad);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(side_pad);
            ui.allocate_ui_with_layout(vec2(content_w, ui.available_height().max(1.0)), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                lobby_body(app, ui, content_w, &tokens);
            });
        });
        ui.add_space(18.0);
    });
}

/// Backward-compatible full-window wrapper for callers that invoke `komaphone_rooms::window` directly.
pub fn window(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if !app.ui.rooms.open {
        forget_lobby_controls(ctx);
        return;
    }
    let tokens = Tokens::get(ctx);
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::unique("komaphone-rooms"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain_to(screen)
        .movable(false)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            ui.painter().rect_filled(screen, 0.0, tokens.canvas);
            let mut root = ui.new_child(egui::UiBuilder::new().max_rect(screen).layout(Layout::top_down(Align::Min)));
            top_bar(app, &mut root);
            if !app.ui.rooms.open {
                forget_lobby_controls(ctx);
                return;
            }
            egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(&mut root, |ui| {
                show(app, ui);
            });
        });
}

fn lobby_body(app: &mut PhotocraftApp, ui: &mut Ui, content_w: f32, tokens: &Tokens) {
    let status = app.session.rooms.status.clone();
    let submission_error = app.session.rooms.submission_error().map(str::to_owned);
    let removed_notice = status.removed_notice.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let status_error = status.error.as_ref().filter(|e| Some(e.trim()) != removed_notice.as_deref());
    let status_notice = status.notice.as_ref().filter(|n| Some(n.trim()) != removed_notice.as_deref());
    let needs_account_card = !status.paired || status.signing_in || status.relocation.is_some() || (status.hosted && !status.signed_in) || !status.polling;
    let has_status_notice = status.blocked || status_error.is_some() || submission_error.is_some() || status_notice.is_some() || status.pending > 0;

    if needs_account_card {
        let border = if status.relocation.is_some() || (status.paired && !status.polling) || (status.hosted && !status.signed_in && status.paired) {
            tokens.warning
        } else {
            tokens.card_border
        };
        matte_card(ui, content_w, 0.0, border, tokens, |ui, _| {
            if !status.paired && !status.signing_in && status.relocation.is_none() {
                ui.label(RichText::new("Sign in to play Party Game").strong().size(16.0).color(tokens.text));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Private games for 2–{MAX_PLAYERS} players. Your local drawings stay saved when the service is unavailable."))
                        .size(12.5)
                        .color(tokens.text_dim),
                );
                if app.ui.rooms.pending_room_invite.is_some() {
                    ui.add_space(6.0);
                    ui.label(RichText::new("An invite link is ready — sign in below to join the room.").size(12.0).color(tokens.text));
                }
                ui.add_space(10.0);
            }
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                connection(app, ui);
            });
        });
        ui.add_space(12.0);
    } else {
        quiet_account_strip(app, ui, content_w, tokens);
        ui.add_space(10.0);
    }

    if let Some(removed) = removed_notice.as_deref() {
        let mut dismiss_clicked = false;
        matte_card(ui, content_w, 0.0, tokens.danger, tokens, |ui, inner_w| {
            ui.allocate_ui_with_layout(vec2(inner_w, 28.0), Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let dismiss = secondary_button(ui, "Dismiss", tokens);
                remember(ui, "rooms.removed.dismiss", &dismiss);
                if dismiss.clicked() {
                    dismiss_clicked = true;
                }
                let text_w = ui.available_width().max(40.0);
                ui.allocate_ui_with_layout(vec2(text_w, 28.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    status_dot(ui, tokens.danger);
                    ui.add(egui::Label::new(RichText::new(removed).strong().size(13.0).color(tokens.text)).wrap());
                });
            });
        });
        if dismiss_clicked {
            run(app, "komaphone.room.dismissRemoved", json!({}));
        }
        ui.add_space(12.0);
    } else {
        forget_rect(ui.ctx(), "rooms.removed.dismiss");
    }

    if has_status_notice {
        let is_alert = status.blocked || status_error.is_some() || submission_error.is_some();
        let border = if is_alert { tokens.danger } else { tokens.card_border };
        matte_card(ui, content_w, 0.0, border, tokens, |ui, _| {
            ui.spacing_mut().item_spacing.y = 6.0;
            if let Some(error) = status_error {
                ui.horizontal_wrapped(|ui| {
                    status_dot(ui, tokens.danger);
                    ui.label(RichText::new(error).size(12.5).color(tokens.text));
                });
            }
            if let Some(sub_error) = submission_error.as_ref() {
                if status_error != Some(sub_error) {
                    ui.horizontal_wrapped(|ui| {
                        status_dot(ui, tokens.danger);
                        ui.label(RichText::new(sub_error).size(12.5).color(tokens.text));
                    });
                }
                cmd_button(app, ui, "Dismiss", "komaphone.room.dismissError", json!({}), ButtonTone::Secondary, tokens);
            }
            if let Some(notice) = status_notice {
                ui.label(RichText::new(notice).size(12.0).color(tokens.text_dim));
            }
            if status.pending > 0 {
                ui.label(RichText::new(format!("{} request(s) waiting for service confirmation", status.pending)).size(12.0).color(tokens.text_dim));
            }
            if status.blocked {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    cmd_button(app, ui, "Retry pending request", "komaphone.room.retry", json!({}), ButtonTone::Primary, tokens);
                    cmd_button(app, ui, "Keep rejected work and refresh", "komaphone.room.retainRejected", json!({}), ButtonTone::Secondary, tokens);
                });
            }
        });
        ui.add_space(12.0);
    }

    if let Some(room) = status.room {
        forget_rects(ui.ctx(), ["rooms.join.link", "rooms.join.linkSubmit"]);
        set_join_link_error(ui.ctx(), None);
        room_view(app, ui, &room, content_w, tokens);
    } else {
        forget_kick_controls(ui.ctx());
        app.ui.rooms.pending_kick = None;
        app.ui.rooms.pending_kick_room = None;
        if status.paired {
            forget_rects(ui.ctx(), ["rooms.invite.copyLink"]);
            create_join(app, ui, content_w, tokens);
        } else {
            forget_rects(ui.ctx(), ["rooms.join.link", "rooms.join.linkSubmit", "rooms.invite.copyLink", "rooms.mode.animation", "rooms.mode.corpse"]);
        }
    }
}

fn quiet_account_strip(app: &PhotocraftApp, ui: &mut Ui, content_w: f32, tokens: &Tokens) {
    let status = &app.session.rooms.status;
    let (status_text, dot_color) = if status.connected {
        ("Connected", semantic_emerald(tokens))
    } else if status.room.is_none() && status.pending == 0 && status.error.is_none() {
        (if status.hosted { "Signed in · ready" } else { "Ready" }, semantic_emerald(tokens))
    } else {
        ("Service unavailable · reconnecting", tokens.warning)
    };
    let name = status.profile.as_ref().map(|p| p.display_name.as_str()).filter(|n| !n.is_empty()).unwrap_or("Your profile");

    ui.allocate_ui_with_layout(vec2(content_w, 22.0), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new(name).strong().size(12.5).color(tokens.text));
        status_dot(ui, dot_color);
        ui.label(RichText::new(status_text).size(12.5).color(tokens.text_dim));
        if content_w >= 680.0 {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new("Your local drawings stay saved when the service is unavailable.").size(11.5).color(tokens.text_dim));
            });
        }
    });
}

fn connection(app: &mut PhotocraftApp, ui: &mut Ui) {
    crate::komaphone_account::connection_controls(app, ui);
}

fn option_params(state: &RoomUi) -> Value {
    let rotations = state.rotations.clamp(1, 4);
    let minutes = state.minutes.clamp(1, 60);
    json!({
        "mode": if state.corpse { json!({"kind":"exquisite_corpse"}) } else { json!({"kind":"animation","rotations":rotations}) },
        "timer_ms": state.timed.then_some(u64::from(minutes) * 60_000)
    })
}

fn create_join(app: &mut PhotocraftApp, ui: &mut Ui, content_w: f32, tokens: &Tokens) {
    ui.label(RichText::new(format!("Private games for 2–{MAX_PLAYERS} players")).strong().size(18.0).color(tokens.text));
    ui.add_space(4.0);
    ui.label(RichText::new("Start a room for Animation or Exquisite Corpse, or join a friend with a private invite link.").size(12.5).color(tokens.text_dim));
    ui.add_space(14.0);

    let gap = 16.0;
    if content_w >= 720.0 {
        let col_w = (content_w - gap) * 0.5;
        let min_h = 368.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            create_room_card(app, ui, col_w, min_h, tokens);
            join_room_card(app, ui, col_w, min_h, tokens);
        });
    } else {
        create_room_card(app, ui, content_w, 0.0, tokens);
        ui.add_space(gap);
        join_room_card(app, ui, content_w, 0.0, tokens);
    }
}

fn create_room_card(app: &mut PhotocraftApp, ui: &mut Ui, width: f32, min_height: f32, tokens: &Tokens) {
    matte_card(ui, width, min_height, tokens.card_border, tokens, |ui, inner_w| {
        ui.label(RichText::new("Create a room").strong().size(15.5).color(tokens.text));
        ui.add_space(3.0);
        ui.label(RichText::new(format!("Choose a mode and invite up to {} friends.", MAX_PLAYERS.saturating_sub(1))).size(12.0).color(tokens.text_dim));
        ui.add_space(12.0);

        mode_options(ui, &mut app.ui.rooms, inner_w, tokens);
        ui.add_space(16.0);

        let params = option_params(&app.ui.rooms);
        cmd_button(app, ui, "Create room", "komaphone.room.create", params, ButtonTone::Primary, tokens);
    });
}

fn mode_options(ui: &mut Ui, state: &mut RoomUi, inner_w: f32, tokens: &Tokens) {
    state.rotations = state.rotations.clamp(1, 4);
    state.minutes = state.minutes.clamp(1, 60);

    let gap = 10.0;
    if inner_w >= 340.0 {
        let card_w = (inner_w - gap) * 0.5;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let anim = mode_card(ui, card_w, !state.corpse, "Animation", "Pass frames around to build short loops.", false, tokens);
            remember(ui, "rooms.mode.animation", &anim);
            if anim.clicked() {
                state.corpse = false;
            }
            let corpse = mode_card(ui, card_w, state.corpse, "Exquisite Corpse", "Draw head, torso, and legs from a seam.", true, tokens);
            remember(ui, "rooms.mode.corpse", &corpse);
            if corpse.clicked() {
                state.corpse = true;
            }
        });
    } else {
        let anim = mode_card(ui, inner_w, !state.corpse, "Animation", "Pass frames around to build short loops.", false, tokens);
        remember(ui, "rooms.mode.animation", &anim);
        if anim.clicked() {
            state.corpse = false;
        }
        ui.add_space(gap);
        let corpse = mode_card(ui, inner_w, state.corpse, "Exquisite Corpse", "Draw head, torso, and legs from a seam.", true, tokens);
        remember(ui, "rooms.mode.corpse", &corpse);
        if corpse.clicked() {
            state.corpse = true;
        }
    }

    ui.add_space(12.0);
    if !state.corpse {
        ui.allocate_ui_with_layout(vec2(inner_w, 30.0), Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new("Rotations").size(12.5).color(tokens.text));
            let dec = ui
                .add_enabled(state.rotations > 1, styled_button_widget("-", ButtonTone::Secondary, tokens).min_size(vec2(26.0, 26.0)))
                .on_hover_text("Fewer rotations");
            if dec.clicked() {
                state.rotations = state.rotations.saturating_sub(1).max(1);
            }
            let suffix = if state.rotations == 1 { " rotation" } else { " rotations" };
            ui.add(egui::DragValue::new(&mut state.rotations).range(1..=4).suffix(suffix));
            let inc = ui
                .add_enabled(state.rotations < 4, styled_button_widget("+", ButtonTone::Secondary, tokens).min_size(vec2(26.0, 26.0)))
                .on_hover_text("More rotations");
            if inc.clicked() {
                state.rotations = state.rotations.saturating_add(1).min(4);
            }
        });
    } else {
        ui.allocate_ui_with_layout(vec2(inner_w, 30.0), Layout::top_down(Align::Min), |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new("Three parts per creature. With two players, the head author also draws the legs.").size(12.0).color(tokens.text_dim),
                )
                .wrap(),
            );
        });
    }

    ui.add_space(10.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.checkbox(&mut state.timed, "Round timer");
        if state.timed {
            ui.add(egui::DragValue::new(&mut state.minutes).range(1..=60).suffix(" min"));
        } else {
            ui.label(RichText::new("Untimed · submit when ready").size(12.0).color(tokens.text_dim));
        }
    });
}

fn mode_card(ui: &mut Ui, width: f32, selected: bool, title: &str, subtitle: &str, is_corpse: bool, tokens: &Tokens) -> Response {
    let pad = 10.0;
    let preview_h = 66.0;
    let height = pad * 2.0 + preview_h + 8.0 + 18.0 + 3.0 + 30.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(width.max(120.0), height), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));

    if ui.is_rect_visible(rect) {
        let fill = if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() && !selected {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if selected || resp.has_focus() {
            Stroke::new(1.5, tokens.accent)
        } else if resp.hovered() {
            Stroke::new(1.0, tokens.field_border)
        } else {
            Stroke::new(1.0, tokens.card_border)
        };
        let painter = ui.painter();
        painter.rect(rect, CornerRadius::same(CARD_RADIUS), fill, border, StrokeKind::Inside);

        let inner = rect.shrink(pad);
        let preview_rect = Rect::from_min_size(inner.min, vec2(inner.width(), preview_h));
        if is_corpse {
            paint_corpse_mode_preview(painter, preview_rect, tokens);
        } else {
            paint_animation_mode_preview(painter, preview_rect, tokens);
        }

        let title_top = preview_rect.bottom() + 8.0;
        let indicator_d = 12.0;
        let radio_center = pos2(inner.right() - indicator_d * 0.5, title_top + 9.0);
        if selected {
            painter.circle_filled(radio_center, 5.5, tokens.accent);
            painter.circle_filled(radio_center, 2.2, tokens.primary_text);
        } else {
            painter.circle_stroke(radio_center, 5.0, Stroke::new(1.2, tokens.field_border));
        }

        let title_rect = Rect::from_min_size(pos2(inner.left(), title_top), vec2((inner.width() - indicator_d - 6.0).max(20.0), 18.0));
        let mut title_ui = ui.new_child(egui::UiBuilder::new().max_rect(title_rect).layout(Layout::left_to_right(Align::Center)));
        title_ui.set_clip_rect(title_rect);
        title_ui.add(egui::Label::new(RichText::new(title).strong().size(13.0).color(tokens.text)).selectable(false).truncate());

        let sub_rect = Rect::from_min_max(pos2(inner.left(), title_top + 21.0), inner.max);
        let mut sub_ui = ui.new_child(egui::UiBuilder::new().max_rect(sub_rect).layout(Layout::top_down(Align::Min)));
        sub_ui.set_clip_rect(sub_rect);
        sub_ui.add(egui::Label::new(RichText::new(subtitle).size(11.5).color(tokens.text_dim)).selectable(false).wrap());
    }
    resp
}

fn paper_surface(tokens: &Tokens) -> Color32 {
    if tokens.kind.is_dark() { Color32::from_rgb(0xEC, 0xEC, 0xE8) } else { Color32::WHITE }
}

fn ink_color() -> Color32 {
    Color32::from_rgb(0x2A, 0x2D, 0x34)
}

/// Painted 3-frame animation strip preview (pure vector, zero Unicode glyphs).
fn paint_animation_mode_preview(painter: &egui::Painter, rect: Rect, tokens: &Tokens) {
    painter.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.chrome, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let inner = rect.shrink2(vec2(8.0, 9.0));
    let gap = 6.0;
    let frame_w = ((inner.width() - gap * 2.0) / 3.0).max(16.0);
    let frame_h = inner.height().max(16.0);
    let paper = paper_surface(tokens);
    let ink = ink_color();
    let ghost = Color32::from_rgba_unmultiplied(42, 45, 52, 75);

    // Subtle filmstrip sprocket ticks along top and bottom rails.
    for edge_y in [rect.top() + 3.5, rect.bottom() - 5.5] {
        let mut x = rect.left() + 8.0;
        while x + 4.0 <= rect.right() - 8.0 {
            painter.rect_filled(Rect::from_min_size(pos2(x, edge_y), vec2(4.0, 2.0)), 0.0, tokens.card_border);
            x += 10.0;
        }
    }

    let ball_offsets = [(-0.18_f32, 0.20_f32), (0.0, -0.18), (0.18, 0.14)];
    for (i, &(ox, oy)) in ball_offsets.iter().enumerate() {
        let x0 = inner.left() + (frame_w + gap) * i as f32;
        let fr = Rect::from_min_size(pos2(x0, inner.top()), vec2(frame_w, frame_h));
        painter.rect(fr, CornerRadius::same(2), paper, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        let c = fr.center();
        let r = (frame_h * 0.14).clamp(3.0, 6.0);
        // Ground line.
        let floor_y = fr.bottom() - frame_h * 0.22;
        painter.hline(fr.left() + 4.0..=fr.right() - 4.0, floor_y, Stroke::new(1.0, tokens.card_border));
        // Onion-skin ghost of previous frame on frames 2 and 3.
        if let Some(&(px, py)) = i.checked_sub(1).and_then(|prev| ball_offsets.get(prev)) {
            painter.circle_stroke(pos2(c.x + px * frame_w, c.y + py * frame_h), r, Stroke::new(1.0, ghost));
        }
        let pos = pos2(c.x + ox * frame_w, c.y + oy * frame_h);
        let color = if i == 1 { tokens.accent } else { ink };
        painter.circle_filled(pos, r, color);
        if i == 1 {
            painter.line(
                vec![pos2(c.x - frame_w * 0.22, floor_y - 2.0), pos2(c.x, pos.y + r + 2.0), pos2(c.x + frame_w * 0.22, floor_y - 2.0)],
                Stroke::new(1.0, tokens.accent),
            );
        }
    }
}

/// Painted 3-part Exquisite Corpse head/torso/legs preview (pure vector, zero Unicode glyphs).
fn paint_corpse_mode_preview(painter: &egui::Painter, rect: Rect, tokens: &Tokens) {
    painter.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.chrome, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let inner = rect.shrink2(vec2(10.0, 6.0));
    let strip_w = (inner.width() * 0.34).clamp(36.0, 56.0);
    let show_labels = inner.width() >= strip_w + 54.0;
    let strip_left = if show_labels { inner.center().x - (strip_w + 46.0) * 0.5 } else { inner.center().x - strip_w * 0.5 };
    let gap = 2.0;
    let band_h = ((inner.height() - gap * 2.0) / 3.0).max(10.0);
    let paper = paper_surface(tokens);
    let ink = ink_color();

    let labels = ["Head", "Torso", "Legs"];
    for (i, label) in labels.iter().enumerate() {
        let y0 = inner.top() + (band_h + gap) * i as f32;
        let br = Rect::from_min_size(pos2(strip_left, y0), vec2(strip_w, band_h));
        painter.rect(br, CornerRadius::same(1), paper, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        let c = br.center();
        let s = band_h.min(strip_w) * 0.36;
        match i {
            0 => {
                painter.circle_stroke(pos2(c.x, c.y - s * 0.05), s * 0.85, Stroke::new(1.3, ink));
                painter.circle_filled(pos2(c.x - s * 0.28, c.y - s * 0.15), 1.2, ink);
                painter.circle_filled(pos2(c.x + s * 0.28, c.y - s * 0.15), 1.2, ink);
            }
            1 => {
                let torso = Rect::from_center_size(c, vec2(s * 1.4, s * 1.25));
                painter.rect_stroke(torso, CornerRadius::same(2), Stroke::new(1.3, ink), StrokeKind::Middle);
                painter.line_segment([pos2(torso.left(), c.y - 1.0), pos2(torso.left() - s * 0.65, c.y + 3.0)], Stroke::new(1.2, ink));
                painter.line_segment([pos2(torso.right(), c.y - 1.0), pos2(torso.right() + s * 0.65, c.y + 3.0)], Stroke::new(1.2, ink));
            }
            _ => {
                painter.line(vec![pos2(c.x - s * 0.45, br.top() + 2.0), pos2(c.x - s * 0.55, br.bottom() - 3.0)], Stroke::new(1.3, ink));
                painter.line(vec![pos2(c.x + s * 0.45, br.top() + 2.0), pos2(c.x + s * 0.55, br.bottom() - 3.0)], Stroke::new(1.3, ink));
            }
        }
        if i < 2 {
            let seam_y = br.bottom() + gap * 0.5;
            painter.hline(br.left() - 2.0..=br.right() + 2.0, seam_y, Stroke::new(1.2, tokens.accent));
        }
        if show_labels {
            painter.text(pos2(br.right() + 8.0, c.y), egui::Align2::LEFT_CENTER, label, FontId::proportional(10.0), tokens.text_dim);
        }
    }
}

fn join_room_card(app: &mut PhotocraftApp, ui: &mut Ui, width: f32, min_height: f32, tokens: &Tokens) {
    matte_card(ui, width, min_height, tokens.card_border, tokens, |ui, inner_w| {
        let meta = tokens.accessible_meta_on(tokens.card);
        ui.label(RichText::new("Join a friend").strong().size(15.5).color(tokens.text));
        ui.add_space(3.0);
        ui.label(RichText::new("Paste a private room invite link.").size(12.0).color(meta));
        ui.add_space(12.0);

        if let Some(invite) = app.ui.rooms.pending_room_invite.clone() {
            let mut clear_invite = false;
            egui::Frame::NONE
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.accent_border))
                .corner_radius(CornerRadius::same(CARD_RADIUS))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width((inner_w - 20.0).max(1.0));
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(styled_button_widget("Clear", ButtonTone::Secondary, tokens).min_size(vec2(0.0, 22.0)))
                                .on_hover_text("Clear loaded invite link")
                                .clicked()
                            {
                                clear_invite = true;
                            }
                            let text_w = ui.available_width().max(40.0);
                            ui.allocate_ui_with_layout(vec2(text_w, 1.0), Layout::top_down(Align::Min), |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new("Invite link loaded — review and click Join by link.").size(12.0).color(tokens.text)).wrap(),
                                );
                                if let Some(ep) = invite.endpoint.as_deref().filter(|ep| *ep != DEFAULT_ENDPOINT)
                                    && let Some(clean) = sanitize_endpoint_display(ep)
                                {
                                    ui.add_space(2.0);
                                    let note = if app.session.rooms.status.endpoint.as_deref().is_some_and(|cur| cur != ep) {
                                        format!("Service: {clean} (differs from current sign-in)")
                                    } else {
                                        format!("Service: {clean}")
                                    };
                                    ui.add(egui::Label::new(RichText::new(note).size(11.0).color(tokens.accessible_meta_on(tokens.field))).wrap());
                                }
                            });
                        });
                    });
                });
            if clear_invite {
                app.ui.rooms.pending_room_invite = None;
                set_join_link_error(ui.ctx(), None);
            }
            ui.add_space(12.0);
        }

        let link_label = ui.label(RichText::new("Invite link").size(12.5).color(tokens.text));
        ui.add_space(4.0);
        let join_enabled = app.session.is_enabled("komaphone.room.join");
        let btn_w = 104.0;
        let gap = 8.0;
        let input_w = (inner_w - btn_w - gap).max(120.0);
        let hint = if app.ui.rooms.pending_room_invite.is_some() { "Loaded invite ready (or paste another)" } else { "Paste komaphone://room/... link" };
        let mut submit_link = false;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let link_resp = ui
                .add_sized(
                    [input_w, 28.0],
                    egui::TextEdit::singleline(&mut app.ui.rooms.join_link).hint_text(hint).char_limit(crate::file_open::MAX_DEEP_LINK_BYTES),
                )
                .labelled_by(link_label.id);
            remember(ui, "rooms.join.link", &link_resp);
            if link_resp.changed() {
                set_join_link_error(ui.ctx(), None);
            }
            if join_enabled && link_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submit_link = true;
            }
            let btn = ui
                .add_enabled(join_enabled, styled_button_widget_enabled("Join by link", ButtonTone::Primary, join_enabled, tokens).min_size(vec2(btn_w, 28.0)));
            remember(ui, "rooms.join.linkSubmit", &btn);
            if btn.clicked() {
                submit_link = true;
            }
        });

        if submit_link {
            let raw = std::mem::take(&mut app.ui.rooms.join_link);
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                match crate::file_open::parse_komaphone_room_uri(trimmed) {
                    Ok(parsed) => {
                        set_join_link_error(ui.ctx(), None);
                        app.ui.rooms.pending_room_invite = None;
                        let secret = parsed.invitation;
                        if let Err(error) = app.run("komaphone.room.join", json!({"room": parsed.room_id, "invitation": secret})) {
                            let safe = sanitize_secret_error(error, &[trimmed, &secret], "Could not join that room. Check the invite link and try again.");
                            app.ui.status = safe.clone();
                            app.ui.status_error = true;
                            set_join_link_error(ui.ctx(), Some(safe));
                        }
                    }
                    Err(err) => {
                        let safe = sanitize_secret_error(err, &[trimmed], "Invalid room invite link. Check it and try again.");
                        set_join_link_error(ui.ctx(), Some(safe));
                    }
                }
            } else if let Some(pending) = app.ui.rooms.pending_room_invite.take() {
                set_join_link_error(ui.ctx(), None);
                let secret = pending.invitation;
                if let Err(error) = app.run("komaphone.room.join", json!({"room": pending.room_id, "invitation": secret})) {
                    let safe = sanitize_secret_error(error, &[&secret], "Could not join that room. Check the invite link and try again.");
                    app.ui.status = safe.clone();
                    app.ui.status_error = true;
                    set_join_link_error(ui.ctx(), Some(safe));
                }
            } else {
                set_join_link_error(ui.ctx(), Some("Paste a komaphone://room/... link to join.".into()));
            }
        }

        if let Some(err) = get_join_link_error(ui.ctx()) {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                status_dot(ui, tokens.danger);
                ui.add(egui::Label::new(RichText::new(err).size(12.0).color(tokens.text)).wrap());
            });
        }
    });
}

fn room_view(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, content_w: f32, tokens: &Tokens) {
    let actor = app.session.rooms.status.profile.as_ref().map(|p| p.id);
    let moderator = actor == Some(room.moderator);
    let gap = 16.0;

    if content_w >= 720.0 {
        let left_w = ((content_w - gap) * 0.56).round();
        let right_w = (content_w - gap - left_w).max(240.0);
        let has_invite = app.session.rooms.status.invitation_id.is_some() || app.session.rooms.invitation().is_some_and(|inv| inv.room == room.id);
        let min_h = if has_invite { 436.0 } else { 392.0 };
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            game_phase_card(app, ui, room, moderator, left_w, min_h, tokens);
            players_invite_card(app, ui, room, right_w, min_h, tokens);
        });
    } else {
        game_phase_card(app, ui, room, moderator, content_w, 0.0, tokens);
        ui.add_space(gap);
        players_invite_card(app, ui, room, content_w, 0.0, tokens);
    }
}

fn mode_summary(room: &RoomView) -> String {
    let mode = match room.mode {
        Mode::Animation { rotations } => format!("Animation · {rotations} {}", if rotations == 1 { "rotation" } else { "rotations" }),
        Mode::ExquisiteCorpse => "Exquisite Corpse".into(),
    };
    let timer = match room.timer_ms {
        None => "Untimed".into(),
        Some(ms) if ms >= 60_000 && ms.is_multiple_of(60_000) => format!("{} min rounds", ms / 60_000),
        Some(ms) => format!("{} second rounds", ms / 1000),
    };
    format!("{mode} · {timer}")
}

fn game_phase_card(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, moderator: bool, width: f32, min_height: f32, tokens: &Tokens) {
    matte_card(ui, width, min_height, tokens.card_border, tokens, |ui, inner_w| {
        let (phase_label, phase_dot) = match room.phase {
            Phase::Lobby => ("Lobby", tokens.accent),
            Phase::Drawing => ("Drawing", if room.paused.is_some() { tokens.warning } else { semantic_emerald(tokens) }),
            Phase::Transfer => ("Finishing submissions", tokens.warning),
            Phase::Reveal => ("Game finished", tokens.accent),
            Phase::Archived => ("Archived game", tokens.text_dim),
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            status_dot(ui, phase_dot);
            ui.label(RichText::new(phase_label).strong().size(17.5).color(tokens.text));
        });
        ui.add_space(6.0);
        ui.label(RichText::new(mode_summary(room)).size(12.5).color(tokens.text_dim));
        if room.mode == Mode::ExquisiteCorpse && room.phase == Phase::Lobby {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new("With two players, the head author also draws the legs.").size(12.0).color(tokens.text_dim)).wrap());
        }

        if let Some(reason) = room.paused {
            ui.add_space(10.0);
            let text = match reason {
                PauseReason::Moderator => "Paused by the host",
                PauseReason::Disconnected => "Waiting for a disconnected player",
                PauseReason::Restart => "Service restarted — waiting for the host to resume",
            };
            egui::Frame::NONE
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.warning))
                .corner_radius(CornerRadius::same(CARD_RADIUS))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width((inner_w - 20.0).max(1.0));
                    ui.horizontal_wrapped(|ui| {
                        status_dot(ui, tokens.warning);
                        ui.label(RichText::new(text).size(12.5).color(tokens.text));
                    });
                });
        }

        ui.add_space(14.0);
        phase_controls(app, ui, room, moderator, inner_w, tokens);
    });
}

fn phase_controls(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, moderator: bool, inner_w: f32, tokens: &Tokens) {
    if room.phase == Phase::Lobby {
        forget_rect(ui.ctx(), "rooms.returnToGame");
        lobby_controls(app, ui, room, moderator, inner_w, tokens);
        return;
    }
    forget_rects(ui.ctx(), ["rooms.mode.animation", "rooms.mode.corpse"]);
    if matches!(room.phase, Phase::Drawing | Phase::Transfer) {
        drawing_controls(app, ui, room, moderator, tokens);
    } else {
        forget_rect(ui.ctx(), "rooms.returnToGame");
        ui.label(
            RichText::new(if room.phase == Phase::Reveal { "Everyone's drawings are ready to view." } else { "This game has been archived." })
                .size(12.5)
                .color(tokens.text_dim),
        );
        ui.add_space(12.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            if !room.reveal.is_empty() && primary_button(ui, "View finished game", tokens).clicked() {
                app.ui.rooms.view_reveal = true;
                app.ui.rooms.open = false;
                app.ui.komaphone.enabled = true;
            }
            if moderator {
                cmd_button(app, ui, "Archive game", "komaphone.room.archive", json!({}), ButtonTone::Secondary, tokens);
                cmd_button(app, ui, "Next game", "komaphone.room.next", json!({}), ButtonTone::Secondary, tokens);
            }
        });
    }
}

fn lobby_controls(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, moderator: bool, inner_w: f32, tokens: &Tokens) {
    let mut options_open = false;
    if moderator {
        ui.collapsing("Change game options", |ui| {
            options_open = true;
            ui.add_space(6.0);
            mode_options(ui, &mut app.ui.rooms, (inner_w - 22.0).max(200.0), tokens);
            ui.add_space(10.0);
            let params = option_params(&app.ui.rooms);
            cmd_button(app, ui, "Apply options", "komaphone.room.options", params, ButtonTone::Secondary, tokens);
            ui.add_space(4.0);
        });
        ui.add_space(12.0);
    }
    if !options_open {
        forget_rects(ui.ctx(), ["rooms.mode.animation", "rooms.mode.corpse"]);
    }

    let actor = app.session.rooms.status.profile.as_ref().map(|p| p.id);
    let ready = room.members.iter().find(|m| Some(m.participant.id) == actor).is_some_and(|m| m.ready);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        let ready_label = if ready { "Not ready" } else { "Ready" };
        let ready_enabled = app.session.is_enabled("komaphone.room.ready");
        let ready_widget = if !ready_enabled {
            disabled_button_widget(ready_label, tokens)
        } else if ready {
            egui::Button::new(RichText::new(ready_label).size(12.5).color(tokens.text))
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.success))
                .corner_radius(CornerRadius::same(CARD_RADIUS))
                .min_size(vec2(0.0, 28.0))
        } else {
            styled_button_widget(ready_label, ButtonTone::Emerald, tokens)
        };
        let ready_resp = ui.add_enabled(ready_enabled, ready_widget);
        remember(ui, "komaphone.room.ready", &ready_resp);
        if ready_resp.clicked() {
            run(app, "komaphone.room.ready", json!({"ready": !ready}));
        }
        if moderator {
            cmd_button(app, ui, "Start game", "komaphone.room.start", json!({}), ButtonTone::Primary, tokens);
        }
    });
    if room.members.len() < 2 {
        ui.add_space(8.0);
        ui.label(RichText::new("Invite at least one friend to start.").size(11.5).color(tokens.text_dim));
    }
}

fn drawing_controls(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, moderator: bool, tokens: &Tokens) {
    ui.label(RichText::new(format!("Round {}", u16::from(room.round) + 1)).strong().size(14.5).color(tokens.text));
    ui.add_space(6.0);
    if let Some(assignment) = &room.assignment {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if assignment.submitted {
                status_dot(ui, semantic_emerald(tokens));
                ui.label(RichText::new("Submission accepted").size(12.5).color(tokens.text));
            } else {
                status_dot(ui, tokens.accent);
                ui.label(RichText::new("Waiting for your submission").size(12.5).color(tokens.text_dim));
            }
        });
        if !assignment.submitted {
            forget_rect(ui.ctx(), "rooms.returnToGame");
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                cmd_button(app, ui, "Open assigned drawing", "komaphone.room.openDraft", json!({}), ButtonTone::Primary, tokens);
                let note = crate::komaphone_game_view::submission_note(app, room);
                cmd_button(app, ui, "Submit Drawing", "komaphone.room.submit", json!({"note": note}), ButtonTone::Emerald, tokens);
            });
        } else {
            ui.add_space(10.0);
            let back = primary_button(ui, "Return to waiting screen", tokens).on_hover_text("Return to the live round waiting screen");
            remember(ui, "rooms.returnToGame", &back);
            if back.clicked() {
                crate::komaphone_workspace::open_workroom(app);
            }
        }
    } else {
        forget_rect(ui.ctx(), "rooms.returnToGame");
    }
    ui.add_space(8.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        crate::komaphone_game_view::note_editor(app, ui, room);
    });
    if moderator {
        ui.add_space(12.0);
        ui.label(RichText::new("Host controls").strong().size(12.0).color(tokens.text_dim));
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            if room.paused.is_some() {
                cmd_button(app, ui, "Resume", "komaphone.room.resume", json!({}), ButtonTone::Primary, tokens);
            } else {
                cmd_button(app, ui, "Pause", "komaphone.room.pause", json!({}), ButtonTone::Secondary, tokens);
            }
            cmd_button(app, ui, "End and keep incomplete game", "komaphone.room.end", json!({"reason":"Host ended the game"}), ButtonTone::Secondary, tokens);
        });
        let disconnected: Vec<_> = room.members.iter().filter(|m| !m.connected).collect();
        if !disconnected.is_empty() {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
                for member in disconnected {
                    cmd_button(
                        app,
                        ui,
                        &format!("Skip {} with placeholder", member.participant.display_name),
                        "komaphone.room.skip",
                        json!({"participant": member.participant.id, "reason": "Host skipped disconnected participant"}),
                        ButtonTone::Secondary,
                        tokens,
                    );
                }
            });
        }
    }
}

fn players_invite_card(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, width: f32, min_height: f32, tokens: &Tokens) {
    let actor = app.session.rooms.status.profile.as_ref().map(|p| p.id);
    let moderator = actor == Some(room.moderator);
    if app.ui.rooms.pending_kick_room != Some(room.id) || !moderator {
        app.ui.rooms.pending_kick = None;
    }
    if let Some(target) = app.ui.rooms.pending_kick {
        let valid_member = room.phase == Phase::Lobby && room.members.iter().any(|m| m.participant.id == target && Some(target) != actor);
        let valid_waiting = room.waiting.iter().any(|m| m.participant.id == target && Some(target) != actor);
        if !valid_member && !valid_waiting {
            app.ui.rooms.pending_kick = None;
        }
    }
    app.ui.rooms.pending_kick_room = Some(room.id);

    let kick_disabled_tip = app.session.disabled_reason("komaphone.room.kick");
    let mut kick = KickRowState {
        pending: app.ui.rooms.pending_kick,
        enabled: app.session.is_enabled("komaphone.room.kick"),
        disabled_tip: kick_disabled_tip.as_deref(),
        seen_ids: Vec::new(),
        confirmed: None,
    };

    matte_card(ui, width, min_height, tokens.card_border, tokens, |ui, inner_w| {
        ui.horizontal(|ui| {
            ui.set_width(inner_w);
            ui.label(RichText::new("Players").strong().size(15.5).color(tokens.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                badge_chip(ui, &format!("{}/{MAX_PLAYERS}", room.members.len()), tokens.field, tokens.card_border, tokens.text_dim, None);
            });
        });
        ui.add_space(10.0);

        for member in &room.members {
            let is_self = actor == Some(member.participant.id);
            let flags = MemberRowFlags {
                phase: room.phase,
                is_self,
                is_host: member.participant.id == room.moderator,
                can_kick: moderator && !is_self && room.phase == Phase::Lobby,
            };
            member_row(ui, inner_w, member, flags, &mut kick, tokens);
            ui.add_space(6.0);
        }

        if room.phase == Phase::Lobby {
            let remaining = MAX_PLAYERS.saturating_sub(room.members.len());
            if remaining > 0 {
                let slot_label =
                    if remaining == 1 { "Open slot — invite a friend".to_owned() } else { format!("Open slot — up to {remaining} more friends can join") };
                egui::Frame::NONE
                    .fill(tokens.canvas)
                    .stroke(Stroke::new(1.0, tokens.card_border))
                    .corner_radius(CornerRadius::same(CARD_RADIUS))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.set_width((inner_w - 20.0).max(1.0));
                        ui.label(RichText::new(slot_label).size(12.0).color(tokens.text_dim));
                    });
                ui.add_space(6.0);
            }
        }

        for member in &room.waiting {
            ui.add_space(2.0);
            if moderator && Some(member.participant.id) != actor {
                ui.allocate_ui_with_layout(vec2(inner_w, 24.0), Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    kick_controls(ui, member.participant.id, &member.participant.display_name, &mut kick, tokens);
                    let left_w = ui.available_width().max(40.0);
                    ui.allocate_ui_with_layout(vec2(left_w, 24.0), Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("{} · waiting for next game", member.participant.display_name)).size(12.0).color(tokens.text_dim),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&member.participant.display_name);
                    });
                });
            } else {
                ui.label(RichText::new(format!("{} · waiting for next game", member.participant.display_name)).size(12.0).color(tokens.text_dim));
            }
        }

        if moderator {
            ui.add_space(10.0);
            let sep_y = ui.cursor().top();
            ui.painter().hline(ui.cursor().left()..=ui.cursor().left() + inner_w, sep_y, Stroke::new(1.0, tokens.separator));
            ui.add_space(12.0);

            invitation_controls(app, ui, room, tokens);
        } else {
            forget_rects(ui.ctx(), ["rooms.invite.copyLink"]);
        }

        ui.add_space(14.0);
        let footer_sep_y = ui.cursor().top();
        ui.painter().hline(ui.cursor().left()..=ui.cursor().left() + inner_w, footer_sep_y, Stroke::new(1.0, tokens.separator));
        ui.add_space(12.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
            if !moderator && room.members.iter().any(|m| m.participant.id == room.moderator && !m.connected) {
                cmd_button(app, ui, "Claim host role", "komaphone.room.claim", json!({}), ButtonTone::Secondary, tokens);
            }
            cmd_button(app, ui, "Leave room", "komaphone.room.leave", json!({}), ButtonTone::Secondary, tokens);
        });
    });

    app.ui.rooms.pending_kick = kick.pending;
    let previous = ui.ctx().data_mut(|data| {
        let prev = data.get_temp::<Vec<String>>(tracked_kick_ids_key()).unwrap_or_default();
        if kick.seen_ids.is_empty() {
            data.remove::<Vec<String>>(tracked_kick_ids_key());
        } else {
            data.insert_temp(tracked_kick_ids_key(), kick.seen_ids.clone());
        }
        prev
    });
    for stale in previous {
        if !kick.seen_ids.contains(&stale) {
            forget_rect(ui.ctx(), &stale);
        }
    }
    if kick.pending.is_none() {
        forget_rects(ui.ctx(), ["rooms.kick.confirm", "rooms.kick.cancel"]);
    }
    if let Some(target) = kick.confirmed {
        run(app, "komaphone.room.kick", json!({"participant": target}));
    }
}

fn member_row(ui: &mut Ui, inner_w: f32, member: &MemberView, flags: MemberRowFlags, kick: &mut KickRowState<'_>, tokens: &Tokens) {
    let emerald = semantic_emerald(tokens);
    let conn_label = if member.connected { "Connected" } else { "Disconnected" };
    egui::Frame::NONE
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            let row_w = (inner_w - 20.0).max(1.0);
            ui.allocate_ui_with_layout(vec2(row_w, 24.0), Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if flags.can_kick {
                    kick_controls(ui, member.participant.id, &member.participant.display_name, kick, tokens);
                }
                if flags.phase == Phase::Lobby {
                    if member.ready {
                        badge_chip(ui, "Ready", tokens.card, emerald, tokens.text, Some(emerald));
                    } else {
                        badge_chip(ui, "Not ready", tokens.card, tokens.card_border, tokens.text_dim, None);
                    }
                }
                let confirming_this = kick.pending == Some(member.participant.id);
                let hide_conn_text = confirming_this || (member.connected && (row_w < 300.0 || (flags.can_kick && row_w < 390.0)));
                if !hide_conn_text {
                    ui.label(RichText::new(conn_label).size(11.5).color(tokens.text_dim));
                }
                if flags.is_host {
                    badge_chip(ui, "Host", tokens.card, tokens.accent_border, tokens.text, None);
                }
                if flags.is_self {
                    ui.label(RichText::new("You").size(11.0).color(tokens.text_dim));
                }
                let left_w = ui.available_width().max(32.0);
                ui.allocate_ui_with_layout(vec2(left_w, 24.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    status_dot(ui, if member.connected { emerald } else { tokens.warning }).on_hover_text(conn_label);
                    let name = RichText::new(&member.participant.display_name).size(12.5).color(tokens.text);
                    let name = if flags.is_self { name.strong() } else { name };
                    ui.add(egui::Label::new(name).truncate()).on_hover_text(&member.participant.display_name);
                });
            });
        });
}

fn invitation_controls(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, tokens: &Tokens) {
    let active_secret = app.session.rooms.invitation().filter(|inv| inv.room == room.id).map(|inv| inv.secret.clone());
    invitation_controls_with_secret(app, ui, room, active_secret.as_deref(), tokens);
}

fn invitation_controls_with_secret(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, active_secret: Option<&str>, tokens: &Tokens) {
    let now = ui.input(|i| i.time);
    ui.label(RichText::new("Private invitation").strong().size(13.5).color(tokens.text));
    ui.add_space(8.0);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 8.0);
        cmd_button(
            app,
            ui,
            "Create private invitation",
            "komaphone.room.invite",
            json!({"expires_in_ms": 3_600_000, "uses": MAX_PLAYERS.saturating_sub(1)}),
            ButtonTone::Secondary,
            tokens,
        );
        if let Some(secret) = active_secret {
            let copy_link = primary_button(ui, "Copy invite link", tokens);
            remember(ui, "rooms.invite.copyLink", &copy_link);
            if copy_link.clicked() {
                let uri = format_room_invite_uri(room.id.as_str(), secret, app.session.rooms.status.endpoint.as_deref());
                ui.ctx().copy_text(uri);
                set_copy_feedback(ui.ctx(), "Invite link copied", now);
            }
        } else {
            forget_rect(ui.ctx(), "rooms.invite.copyLink");
        }
    });

    if let Some(feedback) = active_copy_feedback(ui.ctx(), now) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            status_dot(ui, semantic_emerald(tokens));
            ui.label(RichText::new(feedback).size(11.5).color(tokens.accessible_meta_on(tokens.card)));
        });
    }

    ui.add_space(6.0);
    ui.add(
        egui::Label::new(RichText::new("Invite links expire after one hour. Share privately.").size(11.5).color(tokens.accessible_meta_on(tokens.card))).wrap(),
    );
}

#[cfg(test)]
mod account_tests {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use egui_kittest::kittest::{NodeT, Queryable};

    #[test]
    fn account_capabilities_are_excluded_from_settings_and_debug() {
        let state = RoomUi { admission: "private-admission".into(), join_link: "komaphone://room/a?invite=private-room-invite".into(), ..RoomUi::default() };
        let saved = serde_json::to_string(&state).unwrap();
        let debug = format!("{state:?}");
        for secret in [&state.admission, "private-room-invite"] {
            assert!(!saved.contains(secret));
            assert!(!debug.contains(secret));
        }
        let restored: RoomUi = serde_json::from_str(&saved).unwrap();
        assert!(restored.admission.is_empty() && restored.join_link.is_empty());

        // Legacy saved UI JSON containing removed manual-entry keys still deserializes cleanly.
        let legacy: RoomUi = serde_json::from_str(r#"{"open":true,"room_id":"old-room","invitation":"old-secret"}"#).unwrap();
        assert!(legacy.open);
    }

    #[test]
    fn paused_account_move_retains_a_visible_sign_out_control() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.rooms.status.relocation = Some(
            serde_json::from_value(json!({
                "id":"00000000000000000000000000000001",
                "from_endpoint":"http://127.0.0.1:43127",
                "to_endpoint":"https://komaphone.tedsoftware.org",
                "profile":"00000000000000000000000000000002",
                "device":"00000000000000000000000000000003"
            }))
            .unwrap(),
        );
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let mut output = ctx.run_ui(
                egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))), ..Default::default() },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| connection(&mut app, ui));
                },
            );
            output.textures_delta.clear();
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.account.signOut").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.account.relocate").is_some());
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn paused_app(pending: usize) -> (tempfile::TempDir, PhotocraftApp) {
        let directory = tempfile::tempdir().unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        // Empty isolated worker provides the command seam, with no endpoint or
        // credential. Presentation below is synthetic and never polled into it.
        app.session.enable_rooms(directory.path().join("rooms.sqlite3"), Default::default()).unwrap();
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted":true,"signed_in":true,"paired":true,"polling":false,"connected":false,"pending":pending,
            "endpoint":"https://komaphone.tedsoftware.org",
            "profile":{"id":"11111111111111111111111111111111","device":"22222222222222222222222222222222","display_name":"Saved account"}
        }))
        .unwrap();
        app.ui.rooms.open = true;
        (directory, app)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn paused_saved_account_reconnect_is_explicit_and_keeps_queued_work_enabled() {
        for pending in [0, 3] {
            let (_directory, app) = paused_app(pending);
            let mut h =
                egui_kittest::Harness::builder().with_size(egui::vec2(1000.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| connection(app, ui), app);
            h.run_steps(3);
            assert!(h.query_by_label("Connection paused").is_some());
            assert!(h.query_by_label("Service unavailable · reconnecting").is_none());
            assert!(!h.get_by_label("Reconnect").accesskit_node().is_disabled());
            assert_eq!(h.state().session.rooms.status.pending, pending);
            assert!(!h.state().session.rooms.status.polling, "rendering never resumes a paused account");
            assert_eq!(h.state().session.rooms.busy(), pending > 0, "rendering does not dispatch Retry");
            if pending == 0 {
                h.get_by_label("Reconnect").click();
                h.run_steps(2);
                assert!(h.state().session.rooms.busy(), "explicit click dispatches existing room.retry");
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn reconnect_is_absent_during_signout_login_relocation_and_active_polling() {
        #[derive(Debug)]
        enum AccountState {
            SignedOut,
            SigningIn,
            Relocating,
            Polling,
        }
        for state in [AccountState::SignedOut, AccountState::SigningIn, AccountState::Relocating, AccountState::Polling] {
            let (_directory, mut app) = paused_app(0);
            match state {
                AccountState::SignedOut => app.session.rooms.status.signed_in = false,
                AccountState::SigningIn => app.session.rooms.status.signing_in = true,
                AccountState::Relocating => {
                    app.session.rooms.status.relocation = Some(
                        serde_json::from_value(json!({
                            "id":"00000000000000000000000000000001",
                            "from_endpoint":"http://127.0.0.1:43127",
                            "to_endpoint":"https://komaphone.tedsoftware.org",
                            "profile":"11111111111111111111111111111111",
                            "device":"22222222222222222222222222222222"
                        }))
                        .unwrap(),
                    );
                }
                AccountState::Polling => app.session.rooms.status.polling = true,
            }
            let mut h =
                egui_kittest::Harness::builder().with_size(egui::vec2(1000.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| connection(app, ui), app);
            h.run_steps(3);
            assert!(h.query_by_label("Reconnect").is_none(), "{state:?}");
            assert!(!h.state().session.rooms.busy(), "presentation never queues a network action");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn leaving_revealed_or_rejected_room_exposes_create_and_join_without_pausing_connection() {
        let directory = tempfile::tempdir().unwrap();
        let db_path = directory.path().join("rooms.sqlite3");
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_rooms(db_path, Default::default()).unwrap();
        app.ui.rooms.open = true;

        // 1. Reopened revealed room shows View finished game, Claim host role, and Leave room.
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true,
            "signed_in": true,
            "paired": true,
            "polling": true,
            "connected": true,
            "pending": 0,
            "blocked": false,
            "endpoint": "https://komaphone.tedsoftware.org",
            "profile": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Laptop player"},
            "room": {
                "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "revision": 100,
                "epoch": 2,
                "phase": "reveal",
                "round": 1,
                "mode": {"kind": "animation", "rotations": 1},
                "timer_ms": null,
                "moderator": "11111111111111111111111111111111",
                "members": [
                    {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Host"}, "connected": false, "ready": true},
                    {"participant": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Laptop player"}, "connected": true, "ready": true}
                ],
                "waiting": [],
                "paused": null,
                "deadline_ms": null,
                "assignment": null,
                "reveal": [{"kind": "missing", "assignment": {"id": {"game": "55555555555555555555555555555555", "chain": 0, "round": 0}, "player": "11111111111111111111111111111111", "project": "66666666666666666666666666666666"}, "reason": "Fixture"}]
            }
        }))
        .unwrap();

        let mut h =
            egui_kittest::Harness::builder().with_size(egui::vec2(1000.0, 760.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);
        assert!(h.query_by_label("View finished game").is_some());
        assert!(!h.get_by_label("Claim host role").accesskit_node().is_disabled());
        assert!(!h.get_by_label("Leave room").accesskit_node().is_disabled());
        assert!(h.query_by_label("Create room").is_none());
        assert!(h.query_by_label("Join by link").is_none());
        assert!(h.query_by_label("Join room").is_none());

        // 2. Post-leave state (and cold-reopen signed-in no-room state) shows Create room and Join by link without manual fields or Connection paused.
        h.state_mut().session.rooms.status.room = None;
        h.state_mut().session.rooms.status.connected = false;
        h.run_steps(3);
        assert!(h.query_by_label("Connection paused").is_none());
        assert!(h.query_by_label("Service unavailable · reconnecting").is_none());
        assert!(h.query_by_label("Signed in · ready").is_some());
        assert!(!h.get_by_label("Create room").accesskit_node().is_disabled());
        assert!(!h.get_by_label("Join by link").accesskit_node().is_disabled());
        assert!(h.query_by_label("Join room").is_none());
        assert!(h.query_by_label("Room ID").is_none());
        assert!(h.query_by_label("Private invitation").is_none());
        assert!(h.query_by_label("Or enter Room ID and invitation manually").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn capture_paused_reconnect_fixture() {
        let Some(directory) = std::env::var_os("KOMAPHONE_RECONNECT_FIXTURES").map(std::path::PathBuf::from) else { return };
        let _gpu = photocraft_testkit::gpu_lock();
        std::fs::create_dir_all(&directory).unwrap();
        for (width, height, pending) in [(1280.0, 800.0, 0), (760.0, 560.0, 3)] {
            let (_data, app) = paused_app(pending);
            let mut h = egui_kittest::Harness::builder()
                .with_size(egui::vec2(width, height))
                .with_pixels_per_point(1.0)
                .wgpu()
                .build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
            PhotocraftApp::setup_context(&h.ctx, crate::theme::ThemeKind::Studio);
            h.run_steps(5);
            assert!(!h.get_by_label("Reconnect").accesskit_node().is_disabled());
            h.render().unwrap().save(directory.join(format!("paused-reconnect-{width}-{height}-pending-{pending}.png"))).unwrap();
        }
    }

    #[test]
    fn format_room_invite_uri_round_trips_and_omits_default_endpoint() {
        let room_id = "0123456789abcdef0123456789abcdef";
        let secret = "c".repeat(64);

        let no_ep = format_room_invite_uri(room_id, &secret, None);
        assert_eq!(no_ep, format!("komaphone://room/{room_id}?invite={secret}"));
        let parsed = crate::file_open::parse_komaphone_room_uri(&no_ep).unwrap();
        assert_eq!((parsed.room_id.as_str(), parsed.invitation.as_str(), parsed.endpoint.as_deref()), (room_id, secret.as_str(), None));

        let default_ep = format_room_invite_uri(room_id, &secret, Some(DEFAULT_ENDPOINT));
        assert_eq!(default_ep, no_ep, "default hosted endpoint must be omitted");

        let custom_ep = format_room_invite_uri(room_id, &secret, Some("http://127.0.0.1:43127"));
        assert!(custom_ep.ends_with("&endpoint=http%3A%2F%2F127.0.0.1%3A43127"), "{custom_ep}");
        let parsed_custom = crate::file_open::parse_komaphone_room_uri(&custom_ep).unwrap();
        assert_eq!(parsed_custom.endpoint.as_deref(), Some("http://127.0.0.1:43127"));
    }

    #[test]
    fn join_link_and_pending_room_invite_are_redacted_in_debug_and_skipped_in_serde() {
        let secret = "SECRET-JOIN-LINK-TOKEN-554433";
        let state = RoomUi {
            join_link: format!("komaphone://room/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa?invite={secret}"),
            pending_room_invite: Some(crate::file_open::DeepLinkRoom {
                room_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                invitation: "SECRET-PENDING-ROOM-889900".into(),
                endpoint: Some("https://komaphone.example.org".into()),
            }),
            ..RoomUi::default()
        };
        let saved = serde_json::to_string(&state).unwrap();
        let debug = format!("{state:?}");
        for s in [secret, "SECRET-PENDING-ROOM-889900"] {
            assert!(!saved.contains(s), "serde must skip {s}");
            assert!(!debug.contains(s), "Debug must redact {s}: {debug}");
        }
        assert!(debug.contains("join_link: \"<redacted>\""), "{debug}");
        let restored: RoomUi = serde_json::from_str(&saved).unwrap();
        assert!(restored.join_link.is_empty());
        assert!(restored.pending_room_invite.is_none());
    }

    #[test]
    fn is_lobby_active_checks_enabled_open_and_excludes_world_and_canvas() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        assert!(!is_lobby_active(&app));
        app.ui.komaphone.enabled = true;
        assert!(!is_lobby_active(&app));
        app.ui.rooms.open = true;
        assert!(is_lobby_active(&app));
        app.ui.world.open = true;
        assert!(!is_lobby_active(&app));
        app.ui.world.open = false;
        app.ui.canvas.open = true;
        assert!(!is_lobby_active(&app));
    }

    #[test]
    fn full_window_lobby_fits_without_clipping_at_1280_and_1600_and_forgets_controls() {
        for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
            let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
            app.ui.komaphone.enabled = true;
            app.ui.rooms.open = true;
            app.custom_titlebar = true;
            app.session.rooms.status = serde_json::from_value(json!({
                "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": false, "pending": 0,
                "endpoint": DEFAULT_ENDPOINT,
                "profile": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}
            }))
            .unwrap();
            app.ui.rooms.pending_room_invite = Some(crate::file_open::DeepLinkRoom {
                room_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                invitation: "SECRET_SHOULD_NEVER_SHOW".into(),
                endpoint: Some("https://relay.example.org".into()),
            });

            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
            let viewport = Rect::from_min_size(egui::Pos2::ZERO, size);
            for _ in 0..2 {
                let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                    top_bar(&mut app, ui);
                    let t = Tokens::get(ui.ctx());
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas)).show(ui, |ui| show(&mut app, ui));
                });
                out.textures_delta.clear();
            }

            for id in [
                "rooms.home",
                "rooms.workroom",
                "workspace.return",
                "account.pill",
                "rooms.mode.animation",
                "rooms.mode.corpse",
                "komaphone.room.create",
                "rooms.join.link",
                "rooms.join.linkSubmit",
            ] {
                let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing `{id}` at {size:?}"));
                assert!(viewport.contains_rect(rect), "control `{id}` clipped at {size:?}: {rect:?}");
            }
            assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.room.join").is_none());
            let pill = crate::komaphone_workspace::control_rect(&ctx, "account.pill").unwrap();
            assert!(pill.right() <= size.x - 138.0, "account pill overlaps caption buttons at {size:?}: {pill:?}");

            // In-room Lobby state fits cleanly too.
            app.session.rooms.status.room = Some(
                serde_json::from_value(json!({
                    "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "revision": 1, "epoch": 1, "phase": "lobby", "round": 0,
                    "mode": {"kind": "animation", "rotations": 2},
                    "timer_ms": null,
                    "moderator": "11111111111111111111111111111111",
                    "members": [
                        {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": false}
                    ],
                    "waiting": [], "paused": null, "deadline_ms": null, "assignment": null, "reveal": []
                }))
                .unwrap(),
            );
            for _ in 0..2 {
                let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                    top_bar(&mut app, ui);
                    let t = Tokens::get(ui.ctx());
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas)).show(ui, |ui| show(&mut app, ui));
                });
                out.textures_delta.clear();
            }
            for id in ["komaphone.room.ready", "komaphone.room.start", "komaphone.room.invite", "komaphone.room.leave"] {
                let rect = crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing in-room `{id}` at {size:?}"));
                assert!(viewport.contains_rect(rect), "in-room `{id}` clipped at {size:?}: {rect:?}");
            }
            assert!(crate::komaphone_workspace::control_rect(&ctx, "rooms.copyId").is_none());
            assert!(crate::komaphone_workspace::control_rect(&ctx, "rooms.invite.copySecret").is_none());
            assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.room.revoke").is_none());
            assert!(crate::komaphone_workspace::control_rect(&ctx, "rooms.join.link").is_none());

            // Active invitation_id no longer surfaces Revoke invitation (replaced by Kick in Batch 6).
            app.session.rooms.status.invitation_id = Some(photocraft_engine::party::RequestId::new(&"9".repeat(32)).unwrap());
            for _ in 0..2 {
                let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
                    top_bar(&mut app, ui);
                    let t = Tokens::get(ui.ctx());
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas)).show(ui, |ui| show(&mut app, ui));
                });
                out.textures_delta.clear();
            }
            assert!(
                crate::komaphone_workspace::control_rect(&ctx, "komaphone.room.revoke").is_none(),
                "revoke button must stay removed even when invitation_id set"
            );

            forget_lobby_controls(&ctx);
            for id in LOBBY_CONTROL_IDS {
                assert!(crate::komaphone_workspace::control_rect(&ctx, id).is_none(), "control `{id}` was not forgotten");
            }
        }
    }

    #[test]
    fn lobby_renders_across_all_themes_and_emerald_button_meets_contrast() {
        fn rel_lum(c: Color32) -> f32 {
            let lin = |v: u8| {
                let s = f32::from(v) / 255.0;
                if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
        }
        fn contrast(a: Color32, b: Color32) -> f32 {
            let (la, lb) = (rel_lum(a), rel_lum(b));
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        }
        for kind in crate::theme::ThemeKind::ALL {
            let tokens = Tokens::for_kind(kind);
            let ratio = contrast(emerald_button_text(&tokens), emerald_button_fill(&tokens));
            assert!(ratio >= 4.5, "emerald button contrast too low for {kind:?}: {ratio:.2}");
            let (confirm_fill, _, confirm_fg, _) = kick_confirm_colors(&tokens);
            let confirm_ratio = contrast(confirm_fg, confirm_fill);
            assert!(confirm_ratio >= 4.5, "kick confirm contrast too low for {kind:?}: {confirm_ratio:.2}");
            let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
            app.ui.komaphone.enabled = true;
            app.ui.rooms.open = true;
            app.ui.theme = kind;
            app.session.rooms.status.paired = true;
            app.session.rooms.status.hosted = true;
            app.session.rooms.status.signed_in = true;
            app.session.rooms.status.polling = true;
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            let mut out =
                ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() }, |ui| {
                    top_bar(&mut app, ui);
                    egui::CentralPanel::default().show(ui, |ui| show(&mut app, ui));
                });
            out.textures_delta.clear();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn join_by_link_clears_secret_and_hides_pending_invite_secret() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_rooms(directory.path().join("rooms.sqlite3"), Default::default()).unwrap();
        app.ui.komaphone.enabled = true;
        app.ui.rooms.open = true;
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
            "endpoint": DEFAULT_ENDPOINT,
            "profile": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}
        }))
        .unwrap();
        let secret = "SECRET_PENDING_INVITE_ABC123";
        app.ui.rooms.pending_room_invite = Some(crate::file_open::DeepLinkRoom {
            room_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            invitation: secret.into(),
            endpoint: Some("https://relay.example.org".into()),
        });
        app.ui.rooms.join_link = format!("komaphone://room/not-a-hex-id?invite={secret}");

        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);

        assert!(h.query_by_label("Invite link loaded — review and click Join by link.").is_some());
        assert!(h.query_by_label("Room ID").is_none());
        assert!(h.query_by_label("Private invitation").is_none());
        assert!(h.query_by_label("Join room").is_none());
        assert!(h.query_by_label("Or enter Room ID and invitation manually").is_none());
        assert!(h.query_by_label(secret).is_none());

        h.get_by_label("Join by link").click();
        h.run_steps(2);
        assert!(h.state().ui.rooms.join_link.is_empty(), "join_link must be cleared after submit");
        let err = get_join_link_error(&h.ctx).expect("invalid room link shows inline error");
        assert!(!err.contains(secret), "inline error must never leak secret: {err}");
        assert!(!h.state().ui.status.contains(secret));

        // Valid link with 64-hex secret dispatches komaphone.room.join (making rooms busy) and clears join_link.
        let valid_secret = "d".repeat(64);
        h.state_mut().ui.rooms.join_link = format!("komaphone://room/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa?invite={valid_secret}");
        h.run_steps(2);
        h.get_by_label("Join by link").click();
        h.run_steps(2);
        assert!(h.state().ui.rooms.join_link.is_empty());
        assert!(h.state().ui.rooms.pending_room_invite.is_none());
        assert!(h.state().session.rooms.busy(), "valid Join by link dispatches komaphone.room.join");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn drawing_phase_lobby_exposes_submit_drawing_without_fabricating_peer_submitted_flags() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.rooms.open = true;
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
            "endpoint": DEFAULT_ENDPOINT,
            "profile": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"},
            "room": {
                "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "revision": 4, "epoch": 1, "phase": "drawing", "round": 1,
                "mode": {"kind": "exquisite_corpse"},
                "timer_ms": 300000,
                "moderator": "11111111111111111111111111111111",
                "members": [
                    {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": true},
                    {"participant": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Alex"}, "connected": true, "ready": false}
                ],
                "waiting": [], "paused": null, "deadline_ms": null,
                "assignment": {
                    "assignment": {"id": {"game": "55555555555555555555555555555555", "chain": 0, "round": 1}, "player": "11111111111111111111111111111111", "project": "66666666666666666666666666666666"},
                    "submitted": false,
                    "reference": null
                },
                "reveal": []
            }
        }))
        .unwrap();

        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);
        assert!(h.query_by_label("Drawing").is_some());
        assert!(h.query_by_label("Open assigned drawing").is_some());
        assert!(h.query_by_label("Submit Drawing").is_some());
        assert!(h.query_by_label("Submitted").is_none(), "must never fabricate per-peer submitted badges from MemberView");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn submitted_drawing_phase_offers_return_to_waiting_screen_and_closes_room() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.komaphone.home_open = true;
        app.ui.rooms.open = true;
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
            "endpoint": DEFAULT_ENDPOINT,
            "profile": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"},
            "room": {
                "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "revision": 5, "epoch": 1, "phase": "drawing", "round": 1,
                "mode": {"kind": "animation", "rotations": 2},
                "timer_ms": null,
                "moderator": "33333333333333333333333333333333",
                "members": [
                    {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": true},
                    {"participant": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Alex"}, "connected": false, "ready": true}
                ],
                "waiting": [], "paused": null, "deadline_ms": null,
                "assignment": {
                    "assignment": {"id": {"game": "55555555555555555555555555555555", "chain": 0, "round": 1}, "player": "11111111111111111111111111111111", "project": "66666666666666666666666666666666"},
                    "submitted": true,
                    "reference": null
                },
                "reveal": []
            }
        }))
        .unwrap();

        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);
        assert!(h.query_by_label("Return to game").is_some(), "top bar should say Return to game during an active round");
        assert!(h.query_by_label("Return to waiting screen").is_some());
        h.get_by_label("Return to waiting screen").click();
        h.run_steps(2);
        assert!(!h.state().ui.rooms.open, "Return to waiting screen must close the room view");
        assert!(!h.state().ui.komaphone.home_open, "Return to waiting screen must exit Home to the active round");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn join_by_link_uses_pending_room_invite_when_input_empty() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_rooms(directory.path().join("rooms.sqlite3"), Default::default()).unwrap();
        app.ui.komaphone.enabled = true;
        app.ui.rooms.open = true;
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
            "endpoint": DEFAULT_ENDPOINT,
            "profile": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}
        }))
        .unwrap();
        let secret = "e".repeat(64);
        app.ui.rooms.pending_room_invite =
            Some(crate::file_open::DeepLinkRoom { room_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(), invitation: secret.clone(), endpoint: None });

        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);
        assert!(h.query_by_label(&secret).is_none(), "pending invite secret must never be rendered");
        assert!(h.query_by_label("Join by link").is_some());
        h.get_by_label("Join by link").click();
        h.run_steps(2);
        assert!(h.state().ui.rooms.pending_room_invite.is_none());
        assert!(h.state().session.rooms.busy(), "clicking Join by link with pending invite dispatches komaphone.room.join");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn invitation_actions_keep_create_copy_link_and_revoke_only() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_rooms(directory.path().join("rooms.sqlite3"), Default::default()).unwrap();
        let room_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let secret = "f".repeat(64);
        let invite_id = "99999999999999999999999999999999";
        let room: RoomView = serde_json::from_value(json!({
            "id": room_id,
            "revision": 1, "epoch": 1, "phase": "lobby", "round": 0,
            "mode": {"kind": "animation", "rotations": 2},
            "timer_ms": null,
            "moderator": "11111111111111111111111111111111",
            "members": [
                {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": false}
            ],
            "waiting": [], "paused": null, "deadline_ms": null, "assignment": null, "reveal": []
        }))
        .unwrap();
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
            "endpoint": DEFAULT_ENDPOINT,
            "invitation_id": invite_id,
            "profile": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"},
            "room": room
        }))
        .unwrap();

        let room_clone = room.clone();
        let secret_clone = secret.clone();
        let mut h = egui_kittest::Harness::builder().with_size(vec2(640.0, 320.0)).build_ui_state(
            move |ui, app: &mut PhotocraftApp| {
                let tokens = Tokens::get(ui.ctx());
                invitation_controls_with_secret(app, ui, &room_clone, Some(&secret_clone), &tokens);
            },
            app,
        );
        h.run_steps(3);
        assert!(h.query_by_label("Create private invitation").is_some());
        assert!(h.query_by_label("Copy invite link").is_some());
        assert!(h.query_by_label("Revoke invitation").is_none(), "Revoke invitation must be removed");
        assert!(h.query_by_label("Copy invitation").is_none(), "Copy invitation must be removed");
        assert!(h.query_by_label("Copy room ID").is_none(), "Copy room ID must be removed");
        assert!(h.query_by_label("Invite links expire after one hour. Share privately.").is_some());
        assert!(h.query_by_label("Invitations expire after one hour. Share the link, or the room ID and invitation, privately.").is_none());

        // Clicking Copy invite link copies the formatted URI and shows confirmation.
        let expected_uri = format_room_invite_uri(room_id, &secret, Some(DEFAULT_ENDPOINT));
        h.get_by_label("Copy invite link").click();
        h.step();
        let copied = h.output().platform_output.commands.iter().any(|cmd| matches!(cmd, egui::OutputCommand::CopyText(s) if s == &expected_uri));
        assert!(copied, "Copy invite link must copy formatted URI");
        h.run_steps(1);
        assert!(h.query_by_label("Invite link copied").is_some());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn non_moderator_lobby_omits_empty_invitation_section() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.rooms.open = true;
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
            "endpoint": DEFAULT_ENDPOINT,
            "profile": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Alex"},
            "room": {
                "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "revision": 1, "epoch": 1, "phase": "lobby", "round": 0,
                "mode": {"kind": "animation", "rotations": 2},
                "timer_ms": null,
                "moderator": "11111111111111111111111111111111",
                "members": [
                    {"participant": {"id": "11111111111111111111111111111111", "device": "22222222222222222222222222222222", "display_name": "Maya"}, "connected": true, "ready": false},
                    {"participant": {"id": "33333333333333333333333333333333", "device": "44444444444444444444444444444444", "display_name": "Alex"}, "connected": true, "ready": false}
                ],
                "waiting": [], "paused": null, "deadline_ms": null, "assignment": null, "reveal": []
            }
        }))
        .unwrap();

        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);
        assert!(h.query_by_label("Private invitation").is_none());
        assert!(h.query_by_label("Copy room ID").is_none());
        assert!(h.query_by_label("Copy invitation").is_none());
        assert!(h.query_by_label("Leave room").is_some());
        assert!(h.query_by_label("Kick").is_none(), "non-moderator must never see Kick button");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn kick_two_step_confirm_waiting_open_slots_and_removed_notice() {
        let directory = tempfile::tempdir().unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.enable_rooms(directory.path().join("rooms.sqlite3"), Default::default()).unwrap();
        app.ui.komaphone.enabled = true;
        app.ui.rooms.open = true;
        let host_id = "11111111111111111111111111111111";
        let peer_id = "33333333333333333333333333333333";
        let wait_id = "55555555555555555555555555555555";
        let make_member =
            |id: &str, dev: &str, name: &str| json!({"participant": {"id": id, "device": dev, "display_name": name}, "connected": true, "ready": false});
        let set_room = |app: &mut PhotocraftApp, phase: &str, members: Vec<Value>, waiting: Vec<Value>| {
            app.session.rooms.status = serde_json::from_value(json!({
                "hosted": true, "signed_in": true, "paired": true, "polling": true, "connected": true, "pending": 0,
                "endpoint": DEFAULT_ENDPOINT,
                "profile": {"id": host_id, "device": "22222222222222222222222222222222", "display_name": "Maya"},
                "room": {
                    "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "revision": 1, "epoch": 1, "phase": phase, "round": 0,
                    "mode": {"kind": "animation", "rotations": 2},
                    "timer_ms": null, "moderator": host_id,
                    "members": members, "waiting": waiting,
                    "paused": null, "deadline_ms": null, "assignment": null, "reveal": []
                }
            }))
            .unwrap();
        };

        // 1 player -> single collapsed open slot for 7 more friends.
        set_room(&mut app, "lobby", vec![make_member(host_id, "22222222222222222222222222222222", "Maya")], vec![]);
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(|ui, app: &mut PhotocraftApp| window(app, ui.ctx()), app);
        h.run_steps(3);
        assert!(h.query_by_label("1/8").is_some());
        assert!(h.query_by_label("Open slot — up to 7 more friends can join").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, &format!("komaphone.room.kick.{host_id}")).is_none());

        // 7 players -> singular open slot.
        let mut seven = Vec::new();
        for i in 0..7u8 {
            seven.push(make_member(&format!("{:032x}", i + 1), &format!("{:032x}", i + 11), &format!("P{i}")));
        }
        set_room(h.state_mut(), "lobby", seven.clone(), vec![]);
        h.state_mut().session.rooms.status.room.as_mut().unwrap().moderator = ParticipantId::new(&format!("{:032x}", 1)).unwrap();
        h.state_mut().session.rooms.status.profile.as_mut().unwrap().id = ParticipantId::new(&format!("{:032x}", 1)).unwrap();
        h.run_steps(3);
        assert!(h.query_by_label("7/8").is_some());
        assert!(h.query_by_label("Open slot — invite a friend").is_some());

        // 8 players -> no open slot.
        seven.push(make_member(&format!("{:032x}", 8), &format!("{:032x}", 18), "P7"));
        set_room(h.state_mut(), "lobby", seven, vec![]);
        h.state_mut().session.rooms.status.room.as_mut().unwrap().moderator = ParticipantId::new(&format!("{:032x}", 1)).unwrap();
        h.state_mut().session.rooms.status.profile.as_mut().unwrap().id = ParticipantId::new(&format!("{:032x}", 1)).unwrap();
        h.run_steps(3);
        assert!(h.query_by_label("8/8").is_some());
        assert!(h.query_by_label("Open slot — invite a friend").is_none());

        // Drawing phase: active peer has no Kick, waiting member has Kick.
        set_room(
            h.state_mut(),
            "drawing",
            vec![make_member(host_id, "22222222222222222222222222222222", "Maya"), make_member(peer_id, "44444444444444444444444444444444", "Alex")],
            vec![make_member(wait_id, "66666666666666666666666666666666", "Sam")],
        );
        h.run_steps(3);
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, &format!("komaphone.room.kick.{peer_id}")).is_none());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, &format!("komaphone.room.kick.{wait_id}")).is_some());

        // Lobby 2-step kick confirm: click Kick -> Cancel -> Kick -> Confirm.
        set_room(
            h.state_mut(),
            "lobby",
            vec![make_member(host_id, "22222222222222222222222222222222", "Maya"), make_member(peer_id, "44444444444444444444444444444444", "Alex")],
            vec![],
        );
        h.run_steps(3);
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, &format!("komaphone.room.kick.{peer_id}")).is_some());
        h.get_by_label("Kick").click();
        h.run_steps(2);
        assert_eq!(h.state().ui.rooms.pending_kick, Some(ParticipantId::new(peer_id).unwrap()));
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "rooms.kick.confirm").is_some());
        h.get_by_label("Cancel").click();
        h.run_steps(2);
        assert_eq!(h.state().ui.rooms.pending_kick, None);

        // Kicked banner renders once even when notice & error carry identical text, and Dismiss dispatches.
        h.state_mut().session.rooms.status.room = None;
        h.state_mut().session.rooms.status.removed_notice = Some("You were removed by the host".into());
        h.state_mut().session.rooms.status.notice = Some("You were removed by the host".into());
        h.state_mut().session.rooms.status.error = Some("You were removed by the host".into());
        h.run_steps(3);
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "rooms.removed.dismiss").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, &format!("komaphone.room.kick.{peer_id}")).is_none());
        let matches =
            h.output().shapes.iter().filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "You were removed by the host")).count();
        assert_eq!(matches, 1, "removed_notice must be deduplicated against notice/error");
    }
}
