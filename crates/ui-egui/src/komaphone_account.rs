//! Decoupled Google Sign-In / Account Pill and Inline Sign-In Gate.
//! All account and room mutations use the existing engine command seam.
use crate::komaphone_workspace::{forget_rect, remember};
use crate::{PhotocraftApp, theme::Tokens};
use egui::{Color32, CornerRadius, Margin, RichText, Sense, Stroke, StrokeKind, pos2, vec2};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const DEFAULT_ENDPOINT: &str = "https://komaphone.tedsoftware.org";

/// Destination to resume automatically once sign-in completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostSignInTarget {
    SharedCanvases,
    PartyGame { join_code: bool },
    DeepLinkInvite,
}

/// Transient presentation state for the persistent Account Pill and Inline Sign-In Gate.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountUi {
    #[serde(skip)]
    pub modal_open: bool,
    #[serde(skip)]
    pub popover_open: bool,
    #[serde(skip)]
    pub post_sign_in: Option<PostSignInTarget>,
    #[serde(skip)]
    pub gate_notice: Option<String>,
    #[serde(skip)]
    action_error: Option<String>,
    #[serde(skip)]
    was_connected: bool,
}

impl std::fmt::Debug for AccountUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountUi")
            .field("modal_open", &self.modal_open)
            .field("popover_open", &self.popover_open)
            .field("post_sign_in", &self.post_sign_in)
            .field("gate_notice", &self.gate_notice.as_ref().map(|_| "<redacted>"))
            .field("action_error", &self.action_error.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

/// Calm semantic emerald reserved for Synced/Ready status indicators.
pub fn semantic_emerald(tokens: &Tokens) -> Color32 {
    tokens.success
}

/// True when the user has a usable paired/signed-in account or an active shared-canvas account.
pub fn is_signed_in_or_paired(app: &PhotocraftApp) -> bool {
    let status = &app.session.rooms.status;
    let room_ready = status.relocation.is_none() && !status.signing_in && status.paired && (!status.hosted || status.signed_in);
    room_ready || app.session.worlds.connected()
}

/// Open the inline Sign-In Gate modal, optionally recording a post-sign-in destination and notice.
pub fn open_sign_in_gate(app: &mut PhotocraftApp, target: Option<PostSignInTarget>, notice: Option<String>) {
    app.ui.account.modal_open = true;
    app.ui.account.popover_open = false;
    app.ui.account.post_sign_in = target;
    app.ui.account.gate_notice = notice;
    app.ui.account.action_error = None;
    app.ui.account.was_connected = is_signed_in_or_paired(app);
}

/// Advance post-sign-in resume transitions and auto-close the modal after connecting.
pub fn sync_post_sign_in(app: &mut PhotocraftApp) {
    let now_connected = is_signed_in_or_paired(app);
    let was_connected = app.ui.account.was_connected;
    app.ui.account.was_connected = now_connected;

    match app.ui.account.post_sign_in {
        Some(PostSignInTarget::SharedCanvases | PostSignInTarget::DeepLinkInvite) => {
            if app.session.worlds.connected() {
                app.ui.account.modal_open = false;
                app.ui.account.popover_open = false;
                app.ui.account.post_sign_in = None;
                app.ui.account.gate_notice = None;
                app.ui.account.action_error = None;
                app.ui.komaphone.home_open = false;
                crate::komaphone_world::open(app);
            }
        }
        Some(PostSignInTarget::PartyGame { .. }) => {
            if now_connected {
                app.ui.account.modal_open = false;
                app.ui.account.popover_open = false;
                app.ui.account.post_sign_in = None;
                app.ui.account.gate_notice = None;
                app.ui.account.action_error = None;
                app.ui.world.open = false;
                app.ui.canvas.open = false;
                app.ui.gallery.open = false;
                app.ui.rooms.view_reveal = false;
                app.ui.rooms.open = true;
                app.ui.komaphone.home_open = false;
            }
        }
        None => {
            if app.ui.account.modal_open && !was_connected && now_connected {
                app.ui.account.modal_open = false;
                app.ui.account.gate_notice = None;
                app.ui.account.action_error = None;
            }
        }
    }
}

fn run(app: &mut PhotocraftApp, id: &str, params: Value) {
    match app.run(id, params) {
        Ok(_) => app.ui.account.action_error = None,
        Err(error) => {
            app.ui.status = error.clone();
            app.ui.account.action_error = Some(error);
        }
    }
}

fn matte_primary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).color(tokens.primary_text))
        .fill(tokens.primary_bg)
        .stroke(Stroke::new(1.0, tokens.accent_border))
        .corner_radius(CornerRadius::same(4))
}

fn matte_secondary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).color(tokens.text))
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.field_border))
        .corner_radius(CornerRadius::same(4))
}

fn matte_disabled_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).color(tokens.text_dim))
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.field_border))
        .corner_radius(CornerRadius::same(4))
}

fn cmd_button(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, label: &str, id: &str, params: Value, primary: bool) -> bool {
    let enabled = app.session.is_enabled(id);
    let widget = if primary {
        if enabled { matte_primary_button(tokens, label) } else { matte_disabled_button(tokens, label) }
    } else {
        matte_secondary_button(tokens, label)
    };
    let response = ui.add_enabled(enabled, widget);
    remember(ui, id, &response);
    if response.clicked() {
        run(app, id, params);
        true
    } else {
        false
    }
}

fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

/// Returns only `<scheme>://<host>[:<port>]` without credentials, paths, query strings,
/// or fragments so invite codes or tokens can never surface in endpoint labels (`HIC-09`).
pub(crate) fn sanitize_endpoint_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let (scheme, rest) = if let Some(rest) = trimmed.strip_prefix("https://") { ("https", rest) } else { ("http", trimmed.strip_prefix("http://")?) };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{host_port}"))
}

fn connection_summary(app: &PhotocraftApp, tokens: &Tokens) -> (&'static str, Color32) {
    let status = &app.session.rooms.status;
    if status.relocation.is_some() {
        ("Account move paused", tokens.warning)
    } else if status.hosted && !status.signed_in {
        ("Sign in to reconnect", tokens.warning)
    } else if status.paired && !status.polling {
        ("Connection paused", tokens.warning)
    } else if status.connected || app.session.worlds.connected() {
        ("Connected", semantic_emerald(tokens))
    } else if status.paired && status.room.is_none() && status.pending == 0 && status.error.is_none() {
        (if status.hosted { "Signed in · ready" } else { "Ready" }, semantic_emerald(tokens))
    } else {
        ("Service unavailable · reconnecting", tokens.warning)
    }
}

fn popover_id() -> egui::Id {
    egui::Id::unique("komaphone-account-popover")
}

/// Persistent top-right Google Sign-In / Account Pill rendered consistently across
/// Home Hub, Solo Drawing, Gallery, and Shared Canvases.
pub fn pill(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    let status = app.session.rooms.status.clone();
    let popup_id = popover_id();

    if status.signing_in {
        egui::Popup::close_id(ui.ctx(), popup_id);
        app.ui.account.popover_open = false;
        let response = paint_status_pill(ui, &tokens, "Signing in…", "Signing in…", tokens.accent, false, false)
            .on_hover_text("Finish signing in with Google in your browser — click to view or cancel");
        remember(ui, "account.pill", &response);
        remember(ui, "komaphone.account.pill", &response);
        if response.clicked() {
            let target = app.ui.account.post_sign_in;
            let notice = app.ui.account.gate_notice.clone();
            open_sign_in_gate(app, target, notice);
        }
        return;
    }

    let has_account = status.paired || status.relocation.is_some() || app.session.worlds.connected();
    if !has_account {
        egui::Popup::close_id(ui.ctx(), popup_id);
        app.ui.account.popover_open = false;
        let response = ui
            .add(matte_secondary_button(&tokens, "Sign in with Google").min_size(vec2(0.0, 26.0)))
            .on_hover_text("Sign in with Google for Party Games and Shared Canvases");
        remember(ui, "account.pill", &response);
        remember(ui, "komaphone.account.pill", &response);
        if response.clicked() {
            open_sign_in_gate(app, None, None);
        }
        return;
    }

    let full_name = status.profile.as_ref().map(|p| p.display_name.as_str()).filter(|name| !name.is_empty()).unwrap_or(if status.relocation.is_some() {
        "Account move"
    } else {
        "Account"
    });
    let short_name = truncate_label(full_name, 18);
    let (status_text, dot_color) = connection_summary(app, &tokens);
    let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let response = paint_status_pill(ui, &tokens, &short_name, full_name, dot_color, true, is_open).on_hover_text(format!("{full_name} · {status_text}"));
    remember(ui, "account.pill", &response);
    remember(ui, "komaphone.account.pill", &response);

    if app.ui.account.modal_open {
        egui::Popup::close_id(ui.ctx(), popup_id);
        app.ui.account.popover_open = false;
        return;
    }

    let popup_frame = egui::Frame::popup(ui.style())
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(12));

    egui::Popup::from_toggle_button_response(&response)
        .id(popup_id)
        .align(egui::RectAlign::BOTTOM_END)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame)
        .show(|ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_min_width(248.0);
                ui.set_max_width(300.0);
                account_popover_body(app, ui, &tokens);
            });
        });

    app.ui.account.popover_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
}

fn paint_status_pill(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    display_text: &str,
    accessible_label: &str,
    dot_color: Color32,
    show_chevron: bool,
    open: bool,
) -> egui::Response {
    let font = egui::FontId::proportional(12.5);
    let galley = ui.painter().layout_no_wrap(display_text.to_owned(), font, tokens.text);
    let pad_x = 9.0;
    let dot_gap = 7.0;
    let dot_w = 7.0;
    let chevron_extra = if show_chevron { 12.0 } else { 0.0 };
    let width = (pad_x + galley.size().x + dot_gap + dot_w + chevron_extra + pad_x).max(64.0);
    let height = 26.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), accessible_label));

    let fill = if response.is_pointer_button_down_on() {
        tokens.pressed
    } else if response.hovered() || open {
        tokens.hover
    } else {
        tokens.field
    };
    let border = if open || response.has_focus() { tokens.accent_border } else { tokens.field_border };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), fill);
    painter.rect_stroke(rect, CornerRadius::same(4), Stroke::new(1.0, border), StrokeKind::Inside);
    if response.has_focus() {
        painter.rect_stroke(rect.expand(1.5), CornerRadius::same(5), Stroke::new(1.5, tokens.accent), StrokeKind::Outside);
    }

    let text_pos = pos2(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5);
    let text_w = galley.size().x;
    painter.galley(text_pos, galley, tokens.text);

    let dot_center = pos2(rect.left() + pad_x + text_w + dot_gap + dot_w * 0.5, rect.center().y);
    painter.circle_filled(dot_center, 3.5, dot_color);

    if show_chevron {
        let c = pos2(rect.right() - pad_x - 3.5, rect.center().y);
        let s = 3.0;
        let stroke = Stroke::new(1.3, tokens.text_dim);
        painter.line_segment([c + vec2(-s, -s * 0.45), c + vec2(0.0, s * 0.55)], stroke);
        painter.line_segment([c + vec2(0.0, s * 0.55), c + vec2(s, -s * 0.45)], stroke);
    }

    response
}

fn account_popover_body(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let status = app.session.rooms.status.clone();
    if app.ui.rooms.display_name.is_empty()
        && let Some(profile) = &status.profile
    {
        app.ui.rooms.display_name = profile.display_name.clone();
    }
    let display_name = status.profile.as_ref().map(|p| p.display_name.as_str()).filter(|name| !name.is_empty()).unwrap_or("Your profile");
    let (status_text, dot_color) = connection_summary(app, tokens);

    ui.label(RichText::new(display_name).strong().color(tokens.text));
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        status_dot(ui, dot_color);
        ui.label(RichText::new(status_text).small().color(tokens.text_dim));
    });
    if let Some(endpoint) = status.endpoint.as_deref().and_then(sanitize_endpoint_display) {
        ui.add(egui::Label::new(RichText::new(endpoint).small().color(tokens.text_faint)).truncate());
    }
    if status.pending > 0 {
        ui.add_space(2.0);
        ui.label(RichText::new(format!("{} request(s) waiting to sync", status.pending)).small().color(tokens.text_dim));
    }
    if let Some(error) = status.error.as_deref() {
        ui.add_space(4.0);
        ui.label(RichText::new(error).small().color(tokens.danger));
    }
    if let Some(notice) = status.notice.as_deref() {
        ui.add_space(2.0);
        ui.label(RichText::new(notice).small().color(tokens.text_dim));
    }

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);

    if let Some(relocation) = &status.relocation {
        ui.label(RichText::new("This account move is paused. Its saved drawings and queued edits are retained.").small().color(tokens.text_dim));
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            if cmd_button(
                app,
                ui,
                tokens,
                "Resume account move",
                "komaphone.account.relocate",
                json!({"endpoint": relocation.to_endpoint, "display_name": app.ui.rooms.display_name}),
                true,
            ) {
                ui.close();
            }
            if cmd_button(app, ui, tokens, "Sign out", "komaphone.account.signOut", json!({}), false) {
                ui.close();
            }
        });
        return;
    }

    if status.paired && !status.polling && (!status.hosted || status.signed_in) {
        ui.label(RichText::new("Reconnect to resume syncing your saved artwork.").small().color(tokens.text_dim));
        ui.add_space(4.0);
        if cmd_button(app, ui, tokens, "Reconnect", "komaphone.room.retry", json!({}), true) {
            ui.close();
        }
        ui.add_space(4.0);
    }

    if status.hosted && !status.signed_in && status.paired {
        if cmd_button(
            app,
            ui,
            tokens,
            "Sign in again",
            "komaphone.account.signIn",
            json!({
                "endpoint": status.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT),
                "display_name": app.ui.rooms.display_name
            }),
            true,
        ) {
            ui.close();
        }
        ui.add_space(4.0);
    }

    if status.profile.is_some() && status.endpoint.as_deref() != Some(DEFAULT_ENDPOINT) {
        ui.collapsing("Move saved profile to hosting", |ui| {
            ui.label(
                RichText::new("Use this after the administrator moves the original service. Google sign-in must prove ownership before queued artwork moves.")
                    .small()
                    .color(tokens.text_dim),
            );
            ui.add_space(4.0);
            if cmd_button(
                app,
                ui,
                tokens,
                "Move saved profile to hosting",
                "komaphone.account.relocate",
                json!({"display_name": app.ui.rooms.display_name}),
                false,
            ) {
                ui.close();
            }
        });
        ui.add_space(4.0);
    }

    if ((status.hosted || status.signed_in) && status.paired) || !status.accounts.is_empty() {
        if status.accounts.len() > 1 {
            ui.label(RichText::new("Switch account").small().color(tokens.text_faint));
            ui.add_space(2.0);
            for account in &status.accounts {
                if status.account_slot.as_deref() == Some(&account.id) {
                    continue;
                }
                let label = account.profile.as_ref().map_or("Unfinished sign-in", |profile| profile.display_name.as_str());
                let response = ui.add_enabled(app.session.is_enabled("komaphone.account.select"), matte_secondary_button(tokens, label));
                if response.clicked() {
                    if let Some(endpoint) = &account.endpoint {
                        app.ui.rooms.endpoint = endpoint.clone();
                    }
                    if let Some(profile) = &account.profile {
                        app.ui.rooms.display_name = profile.display_name.clone();
                    }
                    run(app, "komaphone.account.select", json!({"slot": account.id}));
                    ui.close();
                }
            }
            ui.add_space(4.0);
        }
        let use_other = ui.add_enabled(app.session.is_enabled("komaphone.account.select"), matte_secondary_button(tokens, "Use another account"));
        remember(ui, "komaphone.account.select", &use_other);
        if use_other.clicked() {
            run(app, "komaphone.account.select", json!({"slot": null}));
            ui.close();
            open_sign_in_gate(app, None, None);
        }
        ui.add_space(4.0);
    } else if ui.add(matte_secondary_button(tokens, "Connection settings…")).clicked() {
        ui.close();
        open_sign_in_gate(app, None, None);
    }

    if status.signed_in {
        ui.separator();
        ui.add_space(4.0);
        if cmd_button(app, ui, tokens, "Sign out", "komaphone.account.signOut", json!({}), false) {
            ui.close();
        }
    }
}

/// Inline Sign-In Gate modal. Always advances `sync_post_sign_in(app)` even when closed.
pub fn modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    sync_post_sign_in(app);

    if !app.ui.account.modal_open {
        forget_rect(ctx, "account.modal.close");
        forget_rect(ctx, "account.modal.localCanvases");
        return;
    }

    let tokens = Tokens::get(ctx);
    let status = app.session.rooms.status.clone();
    let target = app.ui.account.post_sign_in;
    let gate_notice = app.ui.account.gate_notice.clone();
    let show_local_fallback = matches!(target, Some(PostSignInTarget::SharedCanvases | PostSignInTarget::DeepLinkInvite));
    let sanitized_invite_endpoint = if matches!(target, Some(PostSignInTarget::DeepLinkInvite)) {
        app.ui.world.pending_invite_endpoint.as_deref().and_then(sanitize_endpoint_display)
    } else {
        None
    };

    let heading = match target {
        Some(PostSignInTarget::DeepLinkInvite) => "Sign in to join shared canvas",
        Some(PostSignInTarget::SharedCanvases) => "Sign in for Shared Canvases",
        Some(PostSignInTarget::PartyGame { .. }) => "Sign in for Party Game",
        None => "Sign in with Google",
    };

    let modal_frame = egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(18))
        .shadow(egui::Shadow { offset: [0, 8], blur: 24, spread: 0, color: tokens.shadow });

    let action_error = app.ui.account.action_error.clone();
    let mut dismiss = false;
    let mut open_local_canvases = false;

    let modal_resp = egui::Modal::new(egui::Id::unique("komaphone-account-gate")).frame(modal_frame).backdrop_color(tokens.scrim).show(ctx, |ui| {
        ui.set_min_width(360.0);
        ui.set_max_width(440.0);

        ui.label(RichText::new(heading).size(17.0).strong().color(tokens.text));
        if let Some(ep) = sanitized_invite_endpoint.as_deref() {
            ui.add_space(2.0);
            ui.label(RichText::new(format!("Service: {ep}")).small().color(tokens.text_dim));
        }

        if let Some(notice) = gate_notice.as_deref().filter(|s| !s.is_empty()) {
            ui.add_space(8.0);
            egui::Frame::NONE
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.field_border))
                .corner_radius(CornerRadius::same(4))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.label(RichText::new(notice).color(tokens.text_dim));
                });
        }

        if let Some(error) = status.error.as_deref() {
            ui.add_space(6.0);
            ui.label(RichText::new(error).color(tokens.danger));
        }
        if let Some(error) = action_error.as_deref()
            && status.error.as_deref() != Some(error)
        {
            ui.add_space(4.0);
            ui.label(RichText::new(error).color(tokens.danger));
        }
        if let Some(notice) = status.notice.as_deref() {
            ui.add_space(4.0);
            ui.label(RichText::new(notice).color(tokens.text_dim));
        }
        if show_local_fallback && is_signed_in_or_paired(app) && !app.session.worlds.connected() {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Connecting to Shared Canvases…").color(tokens.text_dim));
            });
        }

        ui.add_space(10.0);
        connection_controls(app, ui);

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            if show_local_fallback {
                let local_resp = ui.add(matte_secondary_button(&tokens, "Open Local Infinite Canvases (offline)"));
                remember(ui, "account.modal.localCanvases", &local_resp);
                if local_resp.clicked() {
                    open_local_canvases = true;
                }
            } else {
                forget_rect(ui.ctx(), "account.modal.localCanvases");
            }
            let close_label = if target.is_some() || status.signing_in { "Cancel" } else { "Close" };
            let close_resp = ui.add(matte_secondary_button(&tokens, close_label));
            remember(ui, "account.modal.close", &close_resp);
            if close_resp.clicked() {
                dismiss = true;
            }
        });
    });

    if modal_resp.should_close() || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        dismiss = true;
    }

    if open_local_canvases {
        let was_deep_link = matches!(app.ui.account.post_sign_in, Some(PostSignInTarget::DeepLinkInvite));
        app.ui.account.modal_open = false;
        app.ui.account.post_sign_in = None;
        app.ui.account.gate_notice = None;
        app.ui.account.action_error = None;
        if was_deep_link && !app.session.rooms.status.signing_in {
            app.ui.world.pending_deep_link = None;
            app.ui.world.pending_invite_endpoint = None;
            app.ui.world.accept_code.clear();
        }
        app.ui.world.open = false;
        crate::komaphone_canvas::open(app);
    } else if dismiss {
        let was_deep_link = matches!(app.ui.account.post_sign_in, Some(PostSignInTarget::DeepLinkInvite));
        app.ui.account.modal_open = false;
        app.ui.account.post_sign_in = None;
        app.ui.account.gate_notice = None;
        app.ui.account.action_error = None;
        if was_deep_link && !app.session.rooms.status.signing_in {
            app.ui.world.pending_deep_link = None;
            app.ui.world.pending_invite_endpoint = None;
            app.ui.world.accept_code.clear();
        }
    }
}

/// Shared account/connection controls rendered in both the Sign-In Gate modal and Party Game window.
/// Reads and writes `app.ui.rooms.{display_name, endpoint, admission, advanced_connection}` for compatibility.
pub fn connection_controls(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    let status = app.session.rooms.status.clone();
    if app.ui.rooms.display_name.is_empty()
        && let Some(profile) = &status.profile
    {
        app.ui.rooms.display_name = profile.display_name.clone();
    }
    if status.signing_in {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Finish signing in with Google in your browser.");
        });
        ui.add_space(6.0);
        cmd_button(app, ui, &tokens, "Cancel sign-in", "komaphone.account.cancel", json!({}), false);
        return;
    }
    if let Some(relocation) = &status.relocation {
        ui.label("This account move is paused. Its saved drawings and queued edits are retained.");
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            cmd_button(
                app,
                ui,
                &tokens,
                "Resume account move",
                "komaphone.account.relocate",
                json!({"endpoint": relocation.to_endpoint, "display_name": app.ui.rooms.display_name}),
                true,
            );
            cmd_button(app, ui, &tokens, "Sign out", "komaphone.account.signOut", json!({}), false);
        });
        return;
    }
    if status.paired {
        let (status_text, dot_color) = if status.hosted && !status.signed_in {
            ("Sign in to reconnect", tokens.warning)
        } else if !status.polling {
            ("Connection paused", tokens.warning)
        } else if status.connected {
            ("Connected", semantic_emerald(&tokens))
        } else if status.room.is_none() && status.pending == 0 && status.error.is_none() {
            (if status.hosted { "Signed in · ready" } else { "Ready" }, semantic_emerald(&tokens))
        } else {
            ("Service unavailable · reconnecting", tokens.warning)
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(status.profile.as_ref().map_or("Your profile", |p| p.display_name.as_str()));
            status_dot(ui, dot_color);
            ui.label(status_text);
        });
        if !status.polling && (!status.hosted || status.signed_in) {
            ui.label(RichText::new("Reconnect to resume syncing your saved artwork.").color(tokens.text_dim));
            // Durable pending work is why a paused account may need Retry; it
            // must not disable this explicit recovery action via Rooms::busy.
            cmd_button(app, ui, &tokens, "Reconnect", "komaphone.room.retry", json!({}), true);
        }
    }
    if !status.paired {
        egui::Grid::new(ui.scope_id().with("room-connection")).num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
            let label = ui.label("Your name");
            ui.add(egui::TextEdit::singleline(&mut app.ui.rooms.display_name).char_limit(96)).labelled_by(label.id);
            ui.end_row();
        });
        ui.add_space(4.0);
        ui.collapsing("First-time service invitation", |ui| {
            let label = ui.label("Enter the private invitation from your service administrator.");
            ui.add(egui::TextEdit::singleline(&mut app.ui.rooms.admission).password(true).char_limit(64)).labelled_by(label.id);
        });
        ui.add_space(6.0);
        let sign_in_enabled = app.session.is_enabled("komaphone.account.signIn");
        let sign_in_widget =
            if sign_in_enabled { matte_primary_button(&tokens, "Sign in with Google") } else { matte_disabled_button(&tokens, "Sign in with Google") };
        let response = ui.add_enabled(sign_in_enabled, sign_in_widget);
        remember(ui, "komaphone.account.signIn", &response);
        if response.clicked() {
            let admission = std::mem::take(&mut app.ui.rooms.admission);
            let endpoint = if app.ui.rooms.advanced_connection { app.ui.rooms.endpoint.as_str() } else { DEFAULT_ENDPOINT };
            run(app, "komaphone.account.signIn", json!({"endpoint": endpoint, "display_name": app.ui.rooms.display_name, "admission": admission}));
        }
        ui.add_space(4.0);
        ui.label(RichText::new("Local drawing is available without signing in.").color(tokens.text_dim));
        ui.collapsing("Advanced connection", |ui| {
            let label = ui.label("Service address");
            ui.add(egui::TextEdit::singleline(&mut app.ui.rooms.endpoint).char_limit(2048)).labelled_by(label.id);
            ui.checkbox(&mut app.ui.rooms.advanced_connection, "Use this custom service address");
            if app.ui.rooms.advanced_connection {
                cmd_button(
                    app,
                    ui,
                    &tokens,
                    "Connect to private network",
                    "komaphone.room.connect",
                    json!({"endpoint": app.ui.rooms.endpoint, "display_name": app.ui.rooms.display_name}),
                    false,
                );
            }
        });
    }
    if status.profile.is_some() && status.endpoint.as_deref() != Some(DEFAULT_ENDPOINT) {
        ui.collapsing("Move this saved profile to hosting", |ui| {
            ui.label("Use this after the administrator moves the original service. Google sign-in must prove ownership before queued artwork moves.");
            cmd_button(
                app,
                ui,
                &tokens,
                "Move saved profile to hosting",
                "komaphone.account.relocate",
                json!({"display_name": app.ui.rooms.display_name}),
                false,
            );
        });
    }
    if ((status.hosted || status.signed_in) && status.paired) || !status.accounts.is_empty() {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if status.signed_in {
                cmd_button(app, ui, &tokens, "Sign out", "komaphone.account.signOut", json!({}), false);
            } else if status.paired {
                cmd_button(
                    app,
                    ui,
                    &tokens,
                    "Sign in again",
                    "komaphone.account.signIn",
                    json!({
                        "endpoint": status.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT),
                        "display_name": app.ui.rooms.display_name
                    }),
                    true,
                );
            }
            cmd_button(app, ui, &tokens, "Use another account", "komaphone.account.select", json!({"slot": null}), false);
        });
        if status.accounts.len() > 1 {
            ui.collapsing("Saved accounts on this computer", |ui| {
                for account in &status.accounts {
                    if status.account_slot.as_deref() == Some(&account.id) {
                        continue;
                    }
                    let label = account.profile.as_ref().map_or("Unfinished sign-in", |profile| profile.display_name.as_str());
                    let response = ui.add_enabled(app.session.is_enabled("komaphone.account.select"), matte_secondary_button(&tokens, label));
                    if response.clicked() {
                        if let Some(endpoint) = &account.endpoint {
                            app.ui.rooms.endpoint = endpoint.clone();
                        }
                        if let Some(profile) = &account.profile {
                            app.ui.rooms.display_name = profile.display_name.clone();
                        }
                        run(app, "komaphone.account.select", json!({"slot": account.id}));
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeKind;
    use photocraft_engine::scene::{OwnerId, shared::DeviceId};
    use photocraft_engine::worlds::Account as WorldAccount;

    fn test_app() -> PhotocraftApp {
        PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default())
    }

    fn test_world_account() -> WorldAccount {
        WorldAccount {
            endpoint: DEFAULT_ENDPOINT.into(),
            profile: OwnerId::new("11111111111111111111111111111111").unwrap(),
            device: DeviceId::new("22222222222222222222222222222222").unwrap(),
        }
    }

    #[test]
    fn account_ui_debug_and_serde_redact_notices_and_skip_transient_fields() {
        let secret = "invite-secret-bearer-token-98765";
        let state = AccountUi {
            modal_open: true,
            popover_open: true,
            post_sign_in: Some(PostSignInTarget::DeepLinkInvite),
            gate_notice: Some(format!("Notice containing {secret}")),
            action_error: Some(format!("Error containing {secret}")),
            was_connected: true,
        };
        let debug = format!("{state:?}");
        assert!(!debug.contains(secret), "Debug output must redact gate_notice (HIC-09): {debug}");
        assert!(debug.contains("<redacted>"));
        let saved = serde_json::to_string(&state).unwrap();
        assert!(!saved.contains(secret), "Serialized state must never store transient gate notices");
        let restored: AccountUi = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored, AccountUi::default());
    }

    #[test]
    fn sanitize_endpoint_strips_credentials_paths_and_invite_secrets() {
        assert_eq!(sanitize_endpoint_display("https://komaphone.tedsoftware.org"), Some("https://komaphone.tedsoftware.org".into()));
        assert_eq!(sanitize_endpoint_display("https://user:secret@example.com:8443/join/SUPERSECRET?token=abc#frag"), Some("https://example.com:8443".into()));
        assert_eq!(sanitize_endpoint_display("http://127.0.0.1:43127/v1"), Some("http://127.0.0.1:43127".into()));
        assert_eq!(sanitize_endpoint_display("komaphone://join/SECRET"), None);
        assert_eq!(sanitize_endpoint_display("https://example.com\nEvil"), None);
        assert_eq!(sanitize_endpoint_display(""), None);
    }

    #[test]
    fn semantic_emerald_matches_dark_and_light_themes() {
        for kind in ThemeKind::ALL {
            let tokens = Tokens::for_kind(kind);
            let emerald = semantic_emerald(&tokens);
            assert_eq!(emerald, tokens.success, "{kind:?}");
            for bg in [tokens.card, tokens.chrome, tokens.dock, tokens.field] {
                let ratio = crate::theme::contrast_ratio(emerald, bg);
                assert!(ratio >= 3.0, "{kind:?}: emerald contrast {ratio:.2} on {bg:?} < 3.0");
            }
        }
        assert_eq!(semantic_emerald(&Tokens::for_kind(ThemeKind::Pro)), Color32::from_rgb(0x2E, 0xA0, 0x67));
        assert_eq!(semantic_emerald(&Tokens::for_kind(ThemeKind::ProLight)), Color32::from_rgb(0x15, 0x80, 0x3D));
    }

    #[test]
    fn is_signed_in_or_paired_reflects_hosted_private_and_world_states() {
        let mut app = test_app();
        assert!(!is_signed_in_or_paired(&app));

        // Paired hosted account that is signed out is not usable.
        app.session.rooms.status.paired = true;
        app.session.rooms.status.hosted = true;
        app.session.rooms.status.signed_in = false;
        assert!(!is_signed_in_or_paired(&app));

        // Signed-in hosted account is usable.
        app.session.rooms.status.signed_in = true;
        assert!(is_signed_in_or_paired(&app));

        // Signing in or relocating is not usable.
        app.session.rooms.status.signing_in = true;
        assert!(!is_signed_in_or_paired(&app));
        app.session.rooms.status.signing_in = false;

        // Private-network paired (non-hosted) is usable without hosted signed_in.
        app.session.rooms.status.hosted = false;
        app.session.rooms.status.signed_in = false;
        assert!(is_signed_in_or_paired(&app));

        // Disconnected room status but connected worlds is still usable.
        app.session.rooms.status.paired = false;
        assert!(!is_signed_in_or_paired(&app));
        app.session.worlds.account = Some(test_world_account());
        assert!(is_signed_in_or_paired(&app));
    }

    #[test]
    fn open_sign_in_gate_sets_modal_and_clears_popover() {
        let mut app = test_app();
        app.ui.account.popover_open = true;
        open_sign_in_gate(&mut app, Some(PostSignInTarget::PartyGame { join_code: true }), Some("Sign in to join".into()));
        assert!(app.ui.account.modal_open);
        assert!(!app.ui.account.popover_open);
        assert_eq!(app.ui.account.post_sign_in, Some(PostSignInTarget::PartyGame { join_code: true }));
        assert_eq!(app.ui.account.gate_notice.as_deref(), Some("Sign in to join"));
    }

    #[test]
    fn sync_post_sign_in_resumes_party_game_target() {
        let mut app = test_app();
        open_sign_in_gate(&mut app, Some(PostSignInTarget::PartyGame { join_code: false }), Some("Need sign-in".into()));
        sync_post_sign_in(&mut app);
        assert!(app.ui.account.modal_open);
        assert!(!app.ui.rooms.open);

        app.session.rooms.status.paired = true;
        app.session.rooms.status.hosted = true;
        app.session.rooms.status.signed_in = true;
        sync_post_sign_in(&mut app);
        assert!(!app.ui.account.modal_open);
        assert!(app.ui.account.post_sign_in.is_none());
        assert!(app.ui.account.gate_notice.is_none());
        assert!(app.ui.rooms.open);
    }

    #[test]
    fn sync_post_sign_in_resumes_shared_canvases_and_deep_link_targets_once_worlds_connect() {
        for target in [PostSignInTarget::SharedCanvases, PostSignInTarget::DeepLinkInvite] {
            let mut app = test_app();
            open_sign_in_gate(&mut app, Some(target), Some("Continue after sign-in".into()));

            // Room paired before world worker activates must wait for worlds.connected().
            app.session.rooms.status.paired = true;
            app.session.rooms.status.hosted = true;
            app.session.rooms.status.signed_in = true;
            sync_post_sign_in(&mut app);
            assert!(app.ui.account.modal_open, "{target:?} waits for worlds.connected()");
            assert!(!app.ui.world.open);

            app.session.worlds.account = Some(test_world_account());
            sync_post_sign_in(&mut app);
            assert!(!app.ui.account.modal_open, "{target:?} closes modal once worlds connect");
            assert!(app.ui.account.post_sign_in.is_none());
            assert!(app.ui.account.gate_notice.is_none());
            assert!(app.ui.world.open, "{target:?} opens Shared Canvases");
        }
    }

    #[test]
    fn sync_post_sign_in_closes_plain_modal_on_connect_transition() {
        let mut app = test_app();
        open_sign_in_gate(&mut app, None, None);
        sync_post_sign_in(&mut app);
        assert!(app.ui.account.modal_open);

        app.session.rooms.status.paired = true;
        app.session.rooms.status.hosted = true;
        app.session.rooms.status.signed_in = true;
        sync_post_sign_in(&mut app);
        assert!(!app.ui.account.modal_open);

        // Re-opening manually while already connected does not immediately close.
        open_sign_in_gate(&mut app, None, None);
        sync_post_sign_in(&mut app);
        assert!(app.ui.account.modal_open);
    }

    #[test]
    fn pill_and_modal_register_and_forget_control_rects() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);

        // Signed-out pill registers both account.pill and komaphone.account.pill.
        for _ in 0..2 {
            let mut output = ctx.run_ui(
                egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| pill(&mut app, ui));
                    modal(&mut app, ui.ctx());
                },
            );
            output.textures_delta.clear();
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.pill").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.account.pill").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.close").is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.localCanvases").is_none());

        // Opening DeepLinkInvite gate shows modal controls, sanitizes endpoint, and never leaks invite secret.
        let secret_code = "secret-invite-code-xyz";
        app.ui.world.accept_code = secret_code.into();
        app.ui.world.pending_invite_endpoint = Some(format!("https://komaphone.tedsoftware.org/join/{secret_code}?s=1"));
        open_sign_in_gate(&mut app, Some(PostSignInTarget::DeepLinkInvite), Some("Sign in to preview invite.".into()));
        for _ in 0..2 {
            let mut output = ctx.run_ui(
                egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| pill(&mut app, ui));
                    modal(&mut app, ui.ctx());
                },
            );
            output.textures_delta.clear();
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.close").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.localCanvases").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.account.signIn").is_some());

        // Closing modal forgets modal-only control rects.
        app.ui.account.modal_open = false;
        let mut output =
            ctx.run_ui(egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| pill(&mut app, ui));
                modal(&mut app, ui.ctx());
            });
        output.textures_delta.clear();
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.close").is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.localCanvases").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn modal_cancel_and_local_canvases_handle_deep_link_state_safely() {
        use egui_kittest::kittest::Queryable;

        let make_deep_link = || crate::file_open::DeepLinkJoin {
            code_or_token: "TOPSECRET-INVITE-TOKEN-999".into(),
            endpoint: Some("https://komaphone.tedsoftware.org".into()),
        };

        // 1. Cancel while NOT signing in clears pending_deep_link and pending_invite_endpoint, and never renders raw secret.
        let mut app = test_app();
        app.ui.world.pending_deep_link = Some(make_deep_link());
        app.ui.world.pending_invite_endpoint = Some("https://komaphone.tedsoftware.org/join/TOPSECRET-INVITE-TOKEN-999".into());
        app.ui.world.accept_code = "TOPSECRET-INVITE-TOKEN-999".into();
        open_sign_in_gate(&mut app, Some(PostSignInTarget::DeepLinkInvite), Some("Sign in to preview this invite.".into()));
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1000.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| pill(app, ui));
                modal(app, ui.ctx());
            },
            app,
        );
        h.run_steps(3);
        assert!(h.query_by_label("Sign in to join shared canvas").is_some());
        assert!(h.query_by_label("Service: https://komaphone.tedsoftware.org").is_some());
        assert!(h.query_by_label("TOPSECRET-INVITE-TOKEN-999").is_none(), "raw invite secret must never render (HIC-09)");
        h.get_by_label("Cancel").click();
        h.run_steps(2);
        assert!(!h.state().ui.account.modal_open);
        assert!(h.state().ui.account.post_sign_in.is_none());
        assert!(h.state().ui.world.pending_deep_link.is_none());
        assert!(h.state().ui.world.pending_invite_endpoint.is_none());
        assert!(h.state().ui.world.accept_code.is_empty());

        // 2. Cancel while signing_in preserves pending_deep_link.
        let mut app2 = test_app();
        app2.session.rooms.status.signing_in = true;
        app2.ui.world.pending_deep_link = Some(make_deep_link());
        app2.ui.world.pending_invite_endpoint = Some("https://komaphone.tedsoftware.org".into());
        open_sign_in_gate(&mut app2, Some(PostSignInTarget::DeepLinkInvite), None);
        let mut h2 = egui_kittest::Harness::builder().with_size(vec2(1000.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| pill(app, ui));
                modal(app, ui.ctx());
            },
            app2,
        );
        h2.run_steps(3);
        h2.get_by_label("Cancel").click();
        h2.run_steps(2);
        assert!(!h2.state().ui.account.modal_open);
        assert!(h2.state().ui.world.pending_deep_link.is_some(), "in-flight sign-in keeps pending deep link");

        // 3. Open Local Infinite Canvases (offline) closes gate and opens local canvases.
        let mut app3 = test_app();
        app3.ui.world.open = true;
        open_sign_in_gate(&mut app3, Some(PostSignInTarget::SharedCanvases), None);
        let mut h3 = egui_kittest::Harness::builder().with_size(vec2(1000.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| pill(app, ui));
                modal(app, ui.ctx());
            },
            app3,
        );
        h3.run_steps(3);
        h3.get_by_label("Open Local Infinite Canvases (offline)").click();
        h3.run_steps(2);
        assert!(!h3.state().ui.account.modal_open);
        assert!(h3.state().ui.account.post_sign_in.is_none());
        assert!(!h3.state().ui.world.open);
        assert!(h3.state().ui.canvas.open);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pill_opens_gate_when_signed_out_and_popover_when_paired() {
        use egui_kittest::kittest::Queryable;

        // Signed-out click opens gate.
        let app = test_app();
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1000.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| pill(app, ui));
                modal(app, ui.ctx());
            },
            app,
        );
        h.run_steps(2);
        h.get_by_label("Sign in with Google").click();
        h.run_steps(2);
        assert!(h.state().ui.account.modal_open);

        // Paired/signed-in paused account pill opens popover with Reconnect & Sign out.
        let mut paired = test_app();
        paired.session.rooms.status = serde_json::from_value(json!({
            "hosted": true,
            "signed_in": true,
            "paired": true,
            "polling": false,
            "connected": false,
            "endpoint": DEFAULT_ENDPOINT,
            "profile": {
                "id": "11111111111111111111111111111111",
                "device": "22222222222222222222222222222222",
                "display_name": "Maya"
            }
        }))
        .unwrap();
        let mut h2 = egui_kittest::Harness::builder().with_size(vec2(1000.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| pill(app, ui));
            },
            paired,
        );
        h2.run_steps(2);
        h2.get_by_label("Maya").click();
        h2.run_steps(2);
        assert!(h2.state().ui.account.popover_open);
        assert!(h2.query_by_label("Connection paused").is_some());
        assert!(h2.query_by_label("Reconnect").is_some());
        assert!(h2.query_by_label("Sign out").is_some());
    }
}
