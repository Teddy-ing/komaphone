//! Decoupled Google Sign-In / Account Pill and Inline Sign-In Gate.
//! All account and room mutations use the existing engine command seam.
use crate::PhotocraftApp;
use crate::komaphone_workspace::{forget_rect, forget_rects, remember};
use crate::theme::{self, ThemeKind, Tokens};
use egui::{Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, pos2, vec2};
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

/// Selected authentication mode inside the Sign-In Gate and Party connection controls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthMode {
    #[default]
    Google,
    LocalSignIn,
    LocalRegister,
    LocalReset,
}

const LOCAL_CONTROL_IDS: &[&str] = &[
    "account.mode.google",
    "account.mode.localSignIn",
    "account.mode.localRegister",
    "account.mode.localReset",
    "account.local.username",
    "account.local.password",
    "account.local.confirmPassword",
    "account.local.resetToken",
    "account.local.admission",
    "komaphone.account.localSignIn",
    "komaphone.account.localRegister",
    "komaphone.account.localResetPassword",
];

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
    #[serde(skip)]
    pub mode: AuthMode,
    #[serde(skip)]
    username: String,
    #[serde(skip)]
    password: String,
    #[serde(skip)]
    confirm_password: String,
    #[serde(skip)]
    reset_token: String,
    #[serde(skip)]
    probed_endpoint: Option<String>,
}

impl AccountUi {
    /// Wipe transient in-memory secret buffers (`HIC-09`).
    pub fn clear_secrets(&mut self) {
        self.password.clear();
        self.confirm_password.clear();
        self.reset_token.clear();
    }
}

impl std::fmt::Debug for AccountUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountUi")
            .field("modal_open", &self.modal_open)
            .field("popover_open", &self.popover_open)
            .field("post_sign_in", &self.post_sign_in)
            .field("mode", &self.mode)
            .field("username", &(!self.username.is_empty()).then_some("<redacted>"))
            .field("password", &(!self.password.is_empty()).then_some("<redacted>"))
            .field("confirm_password", &(!self.confirm_password.is_empty()).then_some("<redacted>"))
            .field("reset_token", &(!self.reset_token.is_empty()).then_some("<redacted>"))
            .field("gate_notice", &self.gate_notice.as_ref().map(|_| "<redacted>"))
            .field("action_error", &self.action_error.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

fn clear_all_secrets(app: &mut PhotocraftApp) {
    app.ui.account.clear_secrets();
    app.ui.rooms.admission.clear();
}

fn active_endpoint(app: &PhotocraftApp) -> &str {
    if app.ui.rooms.advanced_connection { app.ui.rooms.endpoint.as_str() } else { DEFAULT_ENDPOINT }
}

fn maybe_probe_auth_config(app: &mut PhotocraftApp) {
    if !app.session.rooms.available() {
        return;
    }
    let endpoint = active_endpoint(app).to_owned();
    if app.ui.account.probed_endpoint.as_deref() == Some(endpoint.as_str()) {
        return;
    }
    if app.ui.rooms.advanced_connection && app.ui.account.probed_endpoint.is_some() {
        return;
    }
    app.ui.account.probed_endpoint = Some(endpoint.clone());
    let _ = app.session.execute("komaphone.account.checkAuthConfig", json!({"endpoint": endpoint}));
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
    clear_all_secrets(app);
    app.ui.account.modal_open = true;
    app.ui.account.popover_open = false;
    app.ui.account.post_sign_in = target;
    app.ui.account.gate_notice = notice;
    app.ui.account.action_error = None;
    app.ui.account.mode = AuthMode::Google;
    app.ui.account.probed_endpoint = None;
    app.ui.account.was_connected = is_signed_in_or_paired(app);
    maybe_probe_auth_config(app);
}

/// Advance post-sign-in resume transitions and auto-close the modal after connecting.
pub fn sync_post_sign_in(app: &mut PhotocraftApp) {
    let now_connected = is_signed_in_or_paired(app);
    let was_connected = app.ui.account.was_connected;
    app.ui.account.was_connected = now_connected;
    if was_connected && !now_connected {
        clear_all_secrets(app);
    }

    match app.ui.account.post_sign_in {
        Some(PostSignInTarget::SharedCanvases | PostSignInTarget::DeepLinkInvite) => {
            if app.session.worlds.connected() {
                clear_all_secrets(app);
                app.ui.account.mode = AuthMode::Google;
                app.ui.account.modal_open = false;
                app.ui.account.popover_open = false;
                app.ui.account.post_sign_in = None;
                app.ui.account.gate_notice = None;
                app.ui.account.action_error = None;
                app.ui.komaphone.home_open = false;
                crate::komaphone_world::open_shared(app);
            }
        }
        Some(PostSignInTarget::PartyGame { .. }) => {
            if now_connected {
                clear_all_secrets(app);
                app.ui.account.mode = AuthMode::Google;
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
                clear_all_secrets(app);
                app.ui.account.mode = AuthMode::Google;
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

fn theme_hover_id() -> egui::Id {
    egui::Id::unique("komaphone-account-theme-hover")
}

fn forget_popover_controls(ctx: &egui::Context) {
    forget_rect(ctx, "account.popover.signIn");
    forget_rect(ctx, "account.popover.localSignIn");
    for kind in ThemeKind::ALL {
        forget_rect(ctx, &format!("account.theme.{}", kind.id()));
    }
    ctx.data_mut(|d| d.remove::<Option<ThemeKind>>(theme_hover_id()));
}

/// Persistent top-right Account / Theme Pill rendered consistently across
/// Home Hub, Solo Drawing, Party Game, Gallery, Reveal, and Shared Canvases.
pub fn pill(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    let status = app.session.rooms.status.clone();
    let popup_id = popover_id();

    if status.signing_in {
        egui::Popup::close_id(ui.ctx(), popup_id);
        forget_popover_controls(ui.ctx());
        app.ui.account.popover_open = false;
        let hover = if app.ui.account.mode == AuthMode::Google {
            "Finish signing in with Google in your browser — click to view or cancel"
        } else {
            "Signing in — click to view or cancel"
        };
        let response = paint_status_pill(ui, &tokens, "Signing in…", "Signing in…", Some(tokens.accent), false, false).on_hover_text(hover);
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
    let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let response = if has_account {
        let full_name = status.profile.as_ref().map(|p| p.display_name.as_str()).filter(|name| !name.is_empty()).unwrap_or(if status.relocation.is_some() {
            "Account move"
        } else {
            "Account"
        });
        let (status_text, dot_color) = connection_summary(app, &tokens);
        paint_status_pill(ui, &tokens, full_name, full_name, Some(dot_color), true, is_open)
            .on_hover_text(format!("{full_name} · {status_text} (account & theme)"))
    } else {
        paint_status_pill(ui, &tokens, "Sign in", "Sign in", None, true, is_open).on_hover_text("Sign in with Google or choose a theme")
    };
    remember(ui, "account.pill", &response);
    remember(ui, "komaphone.account.pill", &response);

    if app.ui.account.modal_open {
        egui::Popup::close_id(ui.ctx(), popup_id);
        forget_popover_controls(ui.ctx());
        app.ui.account.popover_open = false;
        return;
    }

    let popup_frame = egui::Frame::popup(ui.style())
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(12));

    let mut shown = false;
    egui::Popup::from_toggle_button_response(&response)
        .id(popup_id)
        .align(egui::RectAlign::BOTTOM_END)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame)
        .show(|ui| {
            shown = true;
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_min_width(260.0);
                ui.set_max_width(304.0);
                if has_account {
                    forget_rect(ui.ctx(), "account.popover.signIn");
                    forget_rect(ui.ctx(), "account.popover.localSignIn");
                    account_popover_body(app, ui, &tokens);
                } else {
                    signed_out_popover_body(app, ui, &tokens);
                }
            });
        });

    if !shown {
        forget_popover_controls(ui.ctx());
    }
    app.ui.account.popover_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
}

fn paint_status_pill(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    display_text: &str,
    accessible_label: &str,
    dot_color: Option<Color32>,
    show_chevron: bool,
    open: bool,
) -> egui::Response {
    let font = FontId::proportional(12.5);
    let pad_x = 9.0;
    let dot_extra = if dot_color.is_some() { 14.0 } else { 0.0 };
    let chevron_extra = if show_chevron { 13.0 } else { 0.0 };
    let chrome_w = pad_x * 2.0 + dot_extra + chevron_extra;
    // Dynamic pixel-width elision bounded by available header width minus sibling right-bar reserve
    // (`Share` + collaborator avatars) so names like "Hosted acceptance" display in full on wide
    // windows while cleanly eliding on narrow windows without overlap (`UDB-10`).
    let avail = ui.available_width();
    let max_pill_w = if avail.is_finite() { (avail - 180.0).clamp(96.0, 260.0).min(avail.max(64.0)) } else { 260.0 };
    let max_text_w = (max_pill_w - chrome_w).max(32.0);
    let galley = crate::tab_strip::elided(ui, display_text, font, tokens.text, max_text_w);
    let width = (chrome_w + galley.size().x).clamp(64.0, max_pill_w.max(64.0));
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

    if let Some(color) = dot_color {
        let dot_center = pos2(rect.left() + pad_x + text_w + 10.5, rect.center().y);
        painter.circle_filled(dot_center, 3.5, color);
    }

    if show_chevron {
        let c = pos2(rect.right() - pad_x - 3.5, rect.center().y);
        let s = 3.0;
        let stroke = Stroke::new(1.3, tokens.text_dim);
        painter.line_segment([c + vec2(-s, -s * 0.45), c + vec2(0.0, s * 0.55)], stroke);
        painter.line_segment([c + vec2(0.0, s * 0.55), c + vec2(s, -s * 0.45)], stroke);
    }

    response
}

fn signed_out_popover_body(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let meta_color = accessible_card_meta(tokens);
    ui.label(RichText::new("Not signed in").strong().color(tokens.text));
    ui.add_space(2.0);
    ui.label(RichText::new("Solo Drawing works offline anytime.").small().color(meta_color));
    ui.add_space(8.0);
    let sign_in = ui.add(matte_primary_button(tokens, "Sign in with Google").min_size(vec2(ui.available_width(), 28.0)));
    remember(ui, "account.popover.signIn", &sign_in);
    if sign_in.clicked() {
        ui.close();
        open_sign_in_gate(app, None, None);
    }
    maybe_probe_auth_config(app);
    if app.session.rooms.local_auth_enabled_for(active_endpoint(app)) == Some(true) {
        ui.add_space(4.0);
        let local = ui.add(matte_secondary_button(tokens, "Sign in with username").min_size(vec2(ui.available_width(), 26.0)));
        remember(ui, "account.popover.localSignIn", &local);
        if local.clicked() {
            ui.close();
            open_sign_in_gate(app, None, None);
            app.ui.account.mode = AuthMode::LocalSignIn;
        }
    } else {
        forget_rect(ui.ctx(), "account.popover.localSignIn");
    }
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);
    theme_picker_section(app, ui, tokens);
}

fn accessible_card_meta(tokens: &Tokens) -> Color32 {
    tokens.accessible_meta_on(tokens.card)
}

fn theme_selection_ring(tokens: &Tokens) -> Color32 {
    if theme::contrast_ratio(tokens.accent, tokens.card) >= 3.0 {
        tokens.accent
    } else if theme::contrast_ratio(tokens.accent_border, tokens.card) >= 3.0 {
        tokens.accent_border
    } else {
        tokens.text
    }
}

fn theme_picker_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let meta_color = accessible_card_meta(tokens);
    let ring_color = theme_selection_ring(tokens);
    let current = app.ui.theme;
    let prev_hovered = ui.ctx().data(|d| d.get_temp::<Option<ThemeKind>>(theme_hover_id())).flatten();
    let preview_label = prev_hovered.unwrap_or(current).label();

    ui.horizontal(|ui| {
        ui.label(RichText::new("Theme").size(12.0).strong().color(tokens.text));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(preview_label).size(11.0).color(meta_color)).selectable(false).truncate());
        });
    });
    ui.add_space(4.0);

    let mut next_hovered: Option<ThemeKind> = None;
    let mut picked: Option<ThemeKind> = None;
    for (group_idx, (heading, options)) in
        [("Dark", crate::prefs_ui::DARK_THEME_OPTIONS), ("Light", crate::prefs_ui::LIGHT_THEME_OPTIONS)].into_iter().enumerate()
    {
        if group_idx > 0 {
            ui.add_space(5.0);
        }
        ui.label(RichText::new(heading).size(10.5).color(meta_color));
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            for &(_, kind) in options {
                let selected = current == kind;
                let resp = paint_theme_swatch(ui, kind, selected, tokens, ring_color);
                if resp.hovered() || resp.has_focus() {
                    next_hovered = Some(kind);
                }
                if resp.clicked() {
                    picked = Some(kind);
                }
            }
        });
    }

    if next_hovered != prev_hovered {
        ui.ctx().data_mut(|d| d.insert_temp(theme_hover_id(), next_hovered));
        ui.ctx().request_repaint();
    }
    if let Some(kind) = picked {
        let ctx = ui.ctx().clone();
        app.set_theme(&ctx, kind);
    }
}

fn paint_theme_swatch(ui: &mut egui::Ui, kind: ThemeKind, selected: bool, tokens: &Tokens, ring_color: Color32) -> egui::Response {
    let palette = Tokens::for_kind(kind);
    let label = kind.label();
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let inner = rect.shrink(3.0);
        painter.rect_filled(inner, CornerRadius::same(2), palette.dock);
        painter.rect_filled(Rect::from_min_size(inner.min, vec2(inner.width(), 5.0)), CornerRadius { nw: 2, ne: 2, sw: 0, se: 0 }, palette.chrome);
        painter.rect_filled(
            Rect::from_min_size(pos2(inner.left(), inner.top() + 5.0), vec2(5.0, (inner.height() - 5.0).max(0.0))),
            CornerRadius { nw: 0, ne: 0, sw: 2, se: 0 },
            palette.card,
        );
        painter.circle_filled(inner.right_bottom() - vec2(5.5, 5.5), 2.8, palette.accent);
        painter.rect_stroke(inner, CornerRadius::same(2), Stroke::new(1.0, palette.card_border), StrokeKind::Inside);

        let outer_stroke = if selected {
            Stroke::new(2.0, ring_color)
        } else if resp.hovered() {
            Stroke::new(1.0, tokens.text_dim)
        } else {
            Stroke::new(1.0, tokens.card_border)
        };
        painter.rect_stroke(rect.shrink(1.0), CornerRadius::same(3), outer_stroke, StrokeKind::Inside);
        if resp.has_focus() {
            painter.rect_stroke(rect.expand(1.0), CornerRadius::same(4), Stroke::new(1.5, ring_color), StrokeKind::Outside);
        }
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, label));
    let resp = resp.on_hover_text(label).on_hover_cursor(CursorIcon::PointingHand);
    remember(ui, &format!("account.theme.{}", kind.id()), &resp);
    resp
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
                clear_all_secrets(app);
                ui.close();
            }
        });
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        theme_picker_section(app, ui, tokens);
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

    ui.add_space(4.0);
    ui.separator();
    ui.add_space(6.0);
    theme_picker_section(app, ui, tokens);

    if status.signed_in {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        if cmd_button(app, ui, tokens, "Sign out", "komaphone.account.signOut", json!({}), false) {
            clear_all_secrets(app);
            ui.close();
        }
    }
}

/// Inline Sign-In Gate modal. Always advances `sync_post_sign_in(app)` even when closed.
pub fn modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    sync_post_sign_in(app);

    if !app.ui.account.modal_open {
        forget_rect(ctx, "account.modal.close");
        if !app.ui.rooms.open {
            forget_rects(ctx, LOCAL_CONTROL_IDS.iter().copied());
        }
        return;
    }

    let tokens = Tokens::get(ctx);
    let status = app.session.rooms.status.clone();
    let target = app.ui.account.post_sign_in;
    let gate_notice = app.ui.account.gate_notice.clone();
    let is_shared_target = matches!(target, Some(PostSignInTarget::SharedCanvases | PostSignInTarget::DeepLinkInvite));
    let sanitized_invite_endpoint = if matches!(target, Some(PostSignInTarget::DeepLinkInvite)) {
        app.ui.world.pending_invite_endpoint.as_deref().and_then(sanitize_endpoint_display)
    } else {
        None
    };

    let heading = match target {
        Some(PostSignInTarget::DeepLinkInvite) => "Sign in to join shared canvas",
        Some(PostSignInTarget::SharedCanvases) => "Sign in for Shared Canvases",
        Some(PostSignInTarget::PartyGame { .. }) => "Sign in for Party Game",
        None => match app.ui.account.mode {
            AuthMode::Google => "Sign in with Google",
            AuthMode::LocalSignIn => "Sign in with username",
            AuthMode::LocalRegister => "Create account",
            AuthMode::LocalReset => "Reset password",
        },
    };

    let modal_frame = egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::same(18))
        .shadow(egui::Shadow { offset: [0, 8], blur: 24, spread: 0, color: tokens.shadow });

    let action_error = app.ui.account.action_error.clone();
    let mut dismiss = false;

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
        if is_shared_target && is_signed_in_or_paired(app) && !app.session.worlds.connected() {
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

    if dismiss {
        let was_deep_link = matches!(app.ui.account.post_sign_in, Some(PostSignInTarget::DeepLinkInvite));
        clear_all_secrets(app);
        app.ui.account.mode = AuthMode::Google;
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
        forget_rects(ui.ctx(), LOCAL_CONTROL_IDS.iter().copied());
        clear_all_secrets(app);
        ui.horizontal(|ui| {
            ui.spinner();
            let waiting_text = if app.ui.account.mode == AuthMode::Google { "Finish signing in with Google in your browser." } else { "Signing in…" };
            ui.label(waiting_text);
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
        forget_rects(ui.ctx(), LOCAL_CONTROL_IDS.iter().copied());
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
        maybe_probe_auth_config(app);
        let local_enabled = app.session.rooms.local_auth_enabled_for(active_endpoint(app)) == Some(true);
        if !local_enabled {
            if app.ui.account.mode != AuthMode::Google {
                app.ui.account.mode = AuthMode::Google;
                clear_all_secrets(app);
            }
            forget_rects(ui.ctx(), LOCAL_CONTROL_IDS.iter().copied());
        } else {
            forget_rects(ui.ctx(), LOCAL_CONTROL_IDS.iter().skip(4).copied());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (mode, label, control_id) in [
                    (AuthMode::Google, "Google", "account.mode.google"),
                    (AuthMode::LocalSignIn, "Username", "account.mode.localSignIn"),
                    (AuthMode::LocalRegister, "Create account", "account.mode.localRegister"),
                    (AuthMode::LocalReset, "Reset password", "account.mode.localReset"),
                ] {
                    let selected = app.ui.account.mode == mode;
                    let widget = if selected { matte_primary_button(&tokens, label) } else { matte_secondary_button(&tokens, label) };
                    let resp = ui.add(widget);
                    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, label));
                    remember(ui, control_id, &resp);
                    if resp.clicked() && !selected {
                        clear_all_secrets(app);
                        app.ui.account.action_error = None;
                        app.ui.account.mode = mode;
                    }
                }
            });
            ui.add_space(8.0);
        }
        let endpoint = active_endpoint(app).to_owned();
        match app.ui.account.mode {
            AuthMode::Google => {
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
                    run(app, "komaphone.account.signIn", json!({"endpoint": endpoint, "display_name": app.ui.rooms.display_name, "admission": admission}));
                }
            }
            AuthMode::LocalSignIn => {
                forget_rect(ui.ctx(), "komaphone.account.signIn");
                local_sign_in_form(app, ui, &tokens, &endpoint);
            }
            AuthMode::LocalRegister => {
                forget_rect(ui.ctx(), "komaphone.account.signIn");
                local_register_form(app, ui, &tokens, &endpoint);
            }
            AuthMode::LocalReset => {
                forget_rect(ui.ctx(), "komaphone.account.signIn");
                local_reset_form(app, ui, &tokens, &endpoint);
            }
        }
        ui.add_space(4.0);
        ui.label(RichText::new("Local drawing is available without signing in.").color(tokens.text_dim));
        ui.collapsing("Advanced connection", |ui| {
            let label = ui.label("Service address");
            let ep_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.rooms.endpoint).char_limit(2048)).labelled_by(label.id);
            let toggle_resp = ui.checkbox(&mut app.ui.rooms.advanced_connection, "Use this custom service address");
            if (ep_resp.lost_focus() && app.ui.rooms.advanced_connection) || toggle_resp.changed() {
                app.ui.account.probed_endpoint = None;
            }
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
                if cmd_button(app, ui, &tokens, "Sign out", "komaphone.account.signOut", json!({}), false) {
                    clear_all_secrets(app);
                }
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

fn local_sign_in_form(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, endpoint: &str) {
    let mut submit_enter = false;
    egui::Grid::new(ui.scope_id().with("local-sign-in")).num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
        let user_label = ui.label("Username");
        let user_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.account.username).char_limit(32)).labelled_by(user_label.id);
        remember(ui, "account.local.username", &user_resp);
        ui.end_row();
        let pw_label = ui.label("Password");
        let pw_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.account.password).password(true).char_limit(256)).labelled_by(pw_label.id);
        remember(ui, "account.local.password", &pw_resp);
        submit_enter = pw_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        ui.end_row();
    });
    ui.add_space(6.0);
    let enabled = app.session.is_enabled("komaphone.account.localSignIn");
    let widget = if enabled { matte_primary_button(tokens, "Sign in with username") } else { matte_disabled_button(tokens, "Sign in with username") };
    let resp = ui.add_enabled(enabled, widget);
    remember(ui, "komaphone.account.localSignIn", &resp);
    if resp.clicked() || (enabled && submit_enter) {
        let username = app.ui.account.username.trim().to_owned();
        let mut password = std::mem::take(&mut app.ui.account.password);
        run(app, "komaphone.account.localSignIn", json!({"endpoint": endpoint, "username": username, "password": password}));
        password.clear();
    }
}

fn local_register_form(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, endpoint: &str) {
    egui::Grid::new(ui.scope_id().with("local-register")).num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
        let name_label = ui.label("Your name");
        ui.add(egui::TextEdit::singleline(&mut app.ui.rooms.display_name).char_limit(96)).labelled_by(name_label.id);
        ui.end_row();
        let user_label = ui.label("Username");
        let user_resp = ui
            .add(egui::TextEdit::singleline(&mut app.ui.account.username).char_limit(32).hint_text("3–32 letters, numbers, . _ -"))
            .labelled_by(user_label.id);
        remember(ui, "account.local.username", &user_resp);
        ui.end_row();
        let pw_label = ui.label("Password");
        let pw_resp = ui
            .add(egui::TextEdit::singleline(&mut app.ui.account.password).password(true).char_limit(256).hint_text("At least 12 characters"))
            .labelled_by(pw_label.id);
        remember(ui, "account.local.password", &pw_resp);
        ui.end_row();
        let confirm_label = ui.label("Confirm password");
        let confirm_resp =
            ui.add(egui::TextEdit::singleline(&mut app.ui.account.confirm_password).password(true).char_limit(256)).labelled_by(confirm_label.id);
        remember(ui, "account.local.confirmPassword", &confirm_resp);
        ui.end_row();
        let invite_label = ui.label("Invite code");
        let invite_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.rooms.admission).password(true).char_limit(64)).labelled_by(invite_label.id);
        remember(ui, "account.local.admission", &invite_resp);
        ui.end_row();
    });
    ui.add_space(6.0);
    let enabled = app.session.is_enabled("komaphone.account.localRegister");
    let widget = if enabled {
        matte_primary_button(tokens, "Create account (with invite code)")
    } else {
        matte_disabled_button(tokens, "Create account (with invite code)")
    };
    let resp = ui.add_enabled(enabled, widget);
    remember(ui, "komaphone.account.localRegister", &resp);
    if resp.clicked() {
        let mut password = std::mem::take(&mut app.ui.account.password);
        let mut confirm = std::mem::take(&mut app.ui.account.confirm_password);
        if password != confirm {
            password.clear();
            confirm.clear();
            app.ui.account.action_error = Some("Passwords do not match.".into());
            return;
        }
        confirm.clear();
        let mut admission = std::mem::take(&mut app.ui.rooms.admission);
        let username = app.ui.account.username.trim().to_owned();
        let display_name = app.ui.rooms.display_name.clone();
        run(
            app,
            "komaphone.account.localRegister",
            json!({"endpoint": endpoint, "username": username, "password": password, "display_name": display_name, "admission": admission}),
        );
        password.clear();
        admission.clear();
    }
}

fn local_reset_form(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, endpoint: &str) {
    egui::Grid::new(ui.scope_id().with("local-reset")).num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
        let user_label = ui.label("Username");
        let user_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.account.username).char_limit(32)).labelled_by(user_label.id);
        remember(ui, "account.local.username", &user_resp);
        ui.end_row();
        let token_label = ui.label("Reset code");
        let token_resp = ui.add(egui::TextEdit::singleline(&mut app.ui.account.reset_token).password(true).char_limit(64)).labelled_by(token_label.id);
        remember(ui, "account.local.resetToken", &token_resp);
        ui.end_row();
        let pw_label = ui.label("New password");
        let pw_resp = ui
            .add(egui::TextEdit::singleline(&mut app.ui.account.password).password(true).char_limit(256).hint_text("At least 12 characters"))
            .labelled_by(pw_label.id);
        remember(ui, "account.local.password", &pw_resp);
        ui.end_row();
        let confirm_label = ui.label("Confirm new password");
        let confirm_resp =
            ui.add(egui::TextEdit::singleline(&mut app.ui.account.confirm_password).password(true).char_limit(256)).labelled_by(confirm_label.id);
        remember(ui, "account.local.confirmPassword", &confirm_resp);
        ui.end_row();
    });
    ui.add_space(6.0);
    let enabled = app.session.is_enabled("komaphone.account.localResetPassword");
    let widget = if enabled {
        matte_primary_button(tokens, "Reset password (with reset code)")
    } else {
        matte_disabled_button(tokens, "Reset password (with reset code)")
    };
    let resp = ui.add_enabled(enabled, widget);
    remember(ui, "komaphone.account.localResetPassword", &resp);
    if resp.clicked() {
        let mut password = std::mem::take(&mut app.ui.account.password);
        let mut confirm = std::mem::take(&mut app.ui.account.confirm_password);
        if password != confirm {
            password.clear();
            confirm.clear();
            app.ui.account.action_error = Some("Passwords do not match.".into());
            return;
        }
        confirm.clear();
        let mut reset_token = std::mem::take(&mut app.ui.account.reset_token);
        let username = app.ui.account.username.trim().to_owned();
        run(
            app,
            "komaphone.account.localResetPassword",
            json!({"endpoint": endpoint, "username": username, "reset_token": reset_token, "new_password": password}),
        );
        password.clear();
        reset_token.clear();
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
        let password = "correct-horse-battery-staple-99";
        let reset = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let username = "private_local_user";
        let state = AccountUi {
            modal_open: true,
            popover_open: true,
            post_sign_in: Some(PostSignInTarget::DeepLinkInvite),
            gate_notice: Some(format!("Notice containing {secret}")),
            action_error: Some(format!("Error containing {secret}")),
            was_connected: true,
            mode: AuthMode::LocalReset,
            username: username.into(),
            password: password.into(),
            confirm_password: password.into(),
            reset_token: reset.into(),
            probed_endpoint: Some(DEFAULT_ENDPOINT.into()),
        };
        let debug = format!("{state:?}");
        for marker in [secret, password, reset, username] {
            assert!(!debug.contains(marker), "Debug output must redact secret `{marker}` (HIC-09): {debug}");
        }
        assert!(debug.contains("<redacted>"));
        let saved = serde_json::to_string(&state).unwrap();
        for marker in [secret, password, reset, username] {
            assert!(!saved.contains(marker), "Serialized state must never store `{marker}`");
        }
        let restored: AccountUi = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored, AccountUi::default());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn local_auth_modes_gate_on_config_and_clear_secrets_on_switch_and_close() {
        use egui_kittest::kittest::Queryable;

        let mut app = test_app();
        open_sign_in_gate(&mut app, None, None);
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1000.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| pill(app, ui));
                modal(app, ui.ctx());
            },
            app,
        );
        h.run_steps(2);
        // Unknown config: local auth modes stay hidden.
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.mode.localSignIn").is_none());

        // Server explicitly advertises `local_password_enabled: false`: stays hidden.
        h.state_mut().session.rooms.auth_config = Some((DEFAULT_ENDPOINT.into(), false));
        h.run_steps(2);
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.mode.localSignIn").is_none());

        // Server advertises `local_password_enabled: true`: all 4 mode tabs appear.
        h.state_mut().session.rooms.auth_config = Some((DEFAULT_ENDPOINT.into(), true));
        h.run_steps(2);
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.mode.google").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.mode.localSignIn").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.mode.localRegister").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.mode.localReset").is_some());

        // Switch to LocalSignIn, populate password, then switch to Create account -> password cleared.
        h.get_by_role_and_label(egui::accesskit::Role::RadioButton, "Username").click();
        h.run_steps(2);
        assert_eq!(h.state().ui.account.mode, AuthMode::LocalSignIn);
        assert!(h.query_by_role_and_label(egui::accesskit::Role::Button, "Sign in with username").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "komaphone.account.localSignIn").is_some());
        h.state_mut().ui.account.password = "super-secret-password".into();
        h.state_mut().ui.rooms.admission = "a".repeat(64);

        h.get_by_role_and_label(egui::accesskit::Role::RadioButton, "Create account").click();
        h.run_steps(2);
        assert_eq!(h.state().ui.account.mode, AuthMode::LocalRegister);
        assert!(h.state().ui.account.password.is_empty());
        assert!(h.state().ui.rooms.admission.is_empty());
        assert!(h.query_by_role_and_label(egui::accesskit::Role::Button, "Create account (with invite code)").is_some());

        // Switch to Reset password, enter reset token, close modal -> cleared and mode reset to Google.
        h.get_by_role_and_label(egui::accesskit::Role::RadioButton, "Reset password").click();
        h.run_steps(2);
        assert_eq!(h.state().ui.account.mode, AuthMode::LocalReset);
        assert!(h.query_by_role_and_label(egui::accesskit::Role::Button, "Reset password (with reset code)").is_some());
        h.state_mut().ui.account.reset_token = "b".repeat(64);
        h.state_mut().ui.account.password = "new-secret-password-1".into();
        h.state_mut().ui.account.confirm_password = "new-secret-password-1".into();
        h.get_by_label("Close").click();
        h.run_steps(2);
        assert!(!h.state().ui.account.modal_open);
        assert_eq!(h.state().ui.account.mode, AuthMode::Google);
        assert!(h.state().ui.account.reset_token.is_empty());
        assert!(h.state().ui.account.password.is_empty());
        assert!(h.state().ui.account.confirm_password.is_empty());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "komaphone.account.localResetPassword").is_none());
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
        assert!(crate::komaphone_workspace::control_rect(&ctx, "account.modal.localCanvases").is_none());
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

        // 3. Sign-in gate omits Local Infinite Canvases UI entry point.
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
        assert!(h3.query_by_label("Open Local Infinite Canvases (offline)").is_none());
        assert!(crate::komaphone_workspace::control_rect(&h3.ctx, "account.modal.localCanvases").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pill_opens_theme_popover_when_signed_out_and_account_popover_when_paired() {
        use egui_kittest::kittest::Queryable;
        use std::sync::{Arc, Mutex};

        // Signed-out click opens popover with 14 themes + Sign in with Google button.
        let saved: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let saved_sink = Arc::clone(&saved);
        let mut app = PhotocraftApp::new(
            photocraft_engine::Session::new(),
            crate::Services {
                save_prefs: Some(Box::new(move |json| {
                    if let Ok(mut guard) = saved_sink.lock() {
                        guard.push(json.to_owned());
                    }
                    Ok(())
                })),
                ..Default::default()
            },
        );
        app.ui.komaphone.enabled = true;
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| pill(app, ui));
                });
                modal(app, ui.ctx());
                crate::prefs_ui::tick(app, ui.ctx());
            },
            app,
        );
        h.run_steps(2);
        assert!(!h.state().ui.account.popover_open);
        h.get_by_label("Sign in").click();
        h.run_steps(3);
        assert!(h.state().ui.account.popover_open);
        assert!(!h.state().ui.account.modal_open);
        assert!(h.query_by_label("Not signed in").is_some());
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.popover.signIn").is_some());
        let vp = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 720.0));
        for kind in ThemeKind::ALL {
            let id = format!("account.theme.{}", kind.id());
            let r = crate::komaphone_workspace::control_rect(&h.ctx, &id).unwrap_or_else(|| panic!("missing swatch {id}"));
            assert!(vp.contains_rect(r), "swatch {id} clipped at 1280x720: {r:?}");
        }

        // Switching theme updates app state, prefs, and persists via save_prefs while keeping popover open.
        saved.lock().unwrap().clear();
        h.get_by_role_and_label(egui::accesskit::Role::RadioButton, ThemeKind::SolarizedDark.label()).click();
        h.run_steps(3);
        assert_eq!(h.state().ui.theme, ThemeKind::SolarizedDark);
        assert_eq!(h.state().session.prefs().interface.theme.name(), ThemeKind::SolarizedDark.id());
        assert!(h.state().ui.account.popover_open, "picking a theme keeps popover open for browsing");
        assert!(
            saved.lock().unwrap().iter().any(|s| s.contains(ThemeKind::SolarizedDark.id())),
            "theme change must persist via save_prefs: {:?}",
            saved.lock().unwrap()
        );

        // Clicking Sign in with Google inside the popover opens the Sign-In Gate modal and forgets theme rects.
        h.get_by_label("Sign in with Google").click();
        h.run_steps(3);
        assert!(h.state().ui.account.modal_open);
        assert!(!h.state().ui.account.popover_open);
        assert!(crate::komaphone_workspace::control_rect(&h.ctx, "account.theme.pro").is_none());

        // Paired/signed-in paused account pill opens popover with Reconnect, Sign out, and all 14 themes.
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
        let mut h2 = egui_kittest::Harness::builder().with_size(vec2(1280.0, 720.0)).build_ui_state(
            |ui, app: &mut PhotocraftApp| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| pill(app, ui));
                });
            },
            paired,
        );
        h2.run_steps(2);
        h2.get_by_label("Maya").click();
        h2.run_steps(3);
        assert!(h2.state().ui.account.popover_open);
        assert!(h2.query_by_label("Connection paused").is_some());
        assert!(h2.query_by_label("Reconnect").is_some());
        assert!(h2.query_by_label("Sign out").is_some());
        for kind in ThemeKind::ALL {
            assert!(crate::komaphone_workspace::control_rect(&h2.ctx, &format!("account.theme.{}", kind.id())).is_some());
        }
    }

    #[test]
    fn theme_picker_covers_all_14_themes_and_meets_contrast() {
        let mut seen = std::collections::BTreeSet::new();
        for &(_, kind) in crate::prefs_ui::DARK_THEME_OPTIONS.iter().chain(crate::prefs_ui::LIGHT_THEME_OPTIONS.iter()) {
            assert!(seen.insert(kind.id()), "duplicate theme {}", kind.id());
        }
        assert_eq!(crate::prefs_ui::DARK_THEME_OPTIONS.len(), 7);
        assert_eq!(crate::prefs_ui::LIGHT_THEME_OPTIONS.len(), 7);
        assert_eq!(seen.len(), ThemeKind::ALL.len());
        let ctx = egui::Context::default();
        let mut app = test_app();
        for kind in ThemeKind::ALL {
            assert!(seen.contains(kind.id()), "missing theme {} in picker", kind.id());
            let tokens = Tokens::for_kind(kind);
            assert!(theme::contrast_ratio(super::accessible_card_meta(&tokens), tokens.card) >= 4.5, "{kind:?} meta contrast < 4.5");
            assert!(theme::contrast_ratio(super::theme_selection_ring(&tokens), tokens.card) >= 3.0, "{kind:?} ring contrast < 3.0");
            app.set_theme(&ctx, kind);
            assert_eq!(app.ui.theme, kind);
            assert_eq!(app.session.prefs().interface.theme.name(), kind.id());
        }
    }
}
