//! Dedicated toolbar-free Full-Window Home Hub for Komaphone.
//!
//! Styled in Krita 5's matte neutral desktop grammar via [`theme::Tokens`]: flat surfaces,
//! crisp 1 px dividers and card borders, 3–4 px corners, restrained blue primary accent, and
//! calm emerald strictly on semantic readiness status. All actions cross the existing engine
//! command seam.

use egui::{Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Margin, Pos2, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2};
use photocraft_engine::gallery::GalleryItem;
use photocraft_engine::party::room::{Phase, RoomView};
use photocraft_engine::party::{Mode, ParticipantId, ProjectId};
use serde_json::json;

use crate::komaphone_account::{PostSignInTarget, is_signed_in_or_paired, open_sign_in_gate, semantic_emerald};
use crate::komaphone_gallery::{GallerySection, item_section, thumbnail_texture};
use crate::komaphone_workspace::{TOOLS, forget_rect, forget_rects, open_workroom, remember};
use crate::{PhotocraftApp, menus, theme::Tokens};

const FOOTER_HEIGHT: f32 = 36.0;
const CARD_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const MAX_QUICK_JOIN_CODE_BYTES: usize = 400;
const MAX_INLINE_ROSTER_NAMES: usize = 3;

const DRAWING_CONTROL_IDS: &[&str] = &[
    "workspace.home",
    "workspace.workroom",
    "workspace.room",
    "workspace.worlds",
    "komaphone.project.new",
    "workspace.saveToGallery",
    "edit.undo",
    "edit.redo",
    "edit.freeTransform",
    "select.deselect",
    "view.fitOnScreen",
    "view.actualPixels",
    "brush.presets",
    "brush.settings",
    "layers.menu",
    "workspace.zoom",
    "workspace.dimensions",
];

const HOME_CONTROL_IDS: &[&str] = &[
    "home.gallery",
    "home.banner.signIn",
    "home.removed.dismiss",
    "home.quickJoin.input",
    "home.quickJoin.submit",
    "home.room",
    "home.party.start",
    "home.party.open",
    "home.party.leave",
    "home.worlds",
    "home.localWorlds",
    "home.new",
    "home.resume",
    "home.recent.openGallery",
    "home.recent.0",
    "home.recent.1",
    "home.recent.2",
    "home.recent.3",
    "home.updates",
];

fn quick_join_focus_key() -> egui::Id {
    egui::Id::unique("home-quick-join-focused-prev")
}

fn forget_quick_join_controls(ctx: &egui::Context) {
    forget_rects(ctx, ["home.quickJoin.input", "home.quickJoin.submit"]);
    ctx.data_mut(|d| d.remove::<bool>(quick_join_focus_key()));
}

/// Clear any stale hit-rects from hidden drawing-studio controls while Home Hub is active.
pub(crate) fn forget_drawing_controls(ctx: &egui::Context) {
    forget_rects(ctx, DRAWING_CONTROL_IDS.iter().copied());
    for &(_, label) in TOOLS {
        forget_rect(ctx, &format!("tool.{label}"));
    }
}

/// Clear any stale hit-rects from Home Hub controls when switching into drawing/gallery views.
pub(crate) fn forget_home_controls(ctx: &egui::Context) {
    forget_rects(ctx, HOME_CONTROL_IDS.iter().copied());
    ctx.data_mut(|d| d.remove::<bool>(quick_join_focus_key()));
}

/// Dedicated 48 px Home Hub top bar: matte vector emblem + `"Komaphone"` + single `"Gallery"`
/// button on the left, draggable titlebar gap in the middle, `"Offline ready"` chip + persistent
/// Account Pill + Windows caption buttons on the right.
pub fn top_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    egui::Panel::top("komaphone-home-header")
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
                    let (emblem_rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                    paint_emblem(ui.painter(), emblem_rect, &tokens);
                    ui.label(RichText::new("Komaphone").strong().size(15.0).color(tokens.text));
                    ui.add_space(4.0);
                    let gallery_btn = secondary_button(ui, "Gallery", &tokens).on_hover_text("Browse saved drawings, completed games, and exports");
                    remember(ui, "home.gallery", &gallery_btn);
                    remember(ui, "workspace.gallery", &gallery_btn);
                    if gallery_btn.clicked() {
                        crate::komaphone_gallery::open(app);
                    }
                    ui.cursor().left()
                })
                .inner;

            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 8.0 } else { full.right() };
            let right_rect = Rect::from_min_max(pos2(left_end.min(right_edge), full.top()), pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
            right_ui.spacing_mut().item_spacing.x = 8.0;
            crate::komaphone_account::pill(app, &mut right_ui);
            offline_ready_chip(&mut right_ui, &tokens);
            let right_start = right_ui.cursor().right();

            let drag_l = (left_end + 6.0).min(right_start);
            let drag_r = (right_start - 6.0).max(drag_l);
            let drag_rect = Rect::from_x_y_ranges(drag_l..=drag_r, full.y_range());
            ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), drag_rect));
            if drag_rect.width() > 4.0 {
                let drag_resp = ui.interact(drag_rect, egui::Id::unique("komaphone-home-drag"), Sense::click_and_drag());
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

/// Full-window Home Hub body plus pinned quiet status footer.
pub fn show(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    if !app.ui.komaphone.home_gallery_requested && app.session.gallery.available() && !app.session.gallery.busy() {
        app.ui.komaphone.home_gallery_requested = true;
        let _ = app.run("komaphone.gallery.list", json!({}));
    }

    let full = ui.max_rect();
    let footer_h = FOOTER_HEIGHT.min(full.height());
    let body_rect = Rect::from_min_max(full.min, pos2(full.right(), (full.bottom() - footer_h).max(full.top())));
    let footer_rect = Rect::from_min_max(pos2(full.left(), body_rect.bottom()), full.max);

    ui.scope_builder(egui::UiBuilder::new().max_rect(body_rect), |ui| {
        ui.set_clip_rect(body_rect);
        if body_rect.height() < 580.0 {
            egui::ScrollArea::vertical().id_salt("komaphone-home-scroll").auto_shrink([false, false]).show(ui, |ui| {
                body(app, ui, body_rect.height(), &tokens);
            });
        } else {
            body(app, ui, body_rect.height(), &tokens);
        }
    });

    ui.scope_builder(egui::UiBuilder::new().max_rect(footer_rect), |ui| {
        quiet_footer(app, ui, footer_rect, &tokens);
    });
}

fn body(app: &mut PhotocraftApp, ui: &mut Ui, viewport_h: f32, tokens: &Tokens) {
    let tall = viewport_h >= 720.0;
    let avail_w = ui.available_width();
    let content_w = (avail_w - 48.0).clamp(540.0_f32.min(avail_w.max(1.0)), 1080.0);
    let side_pad = ((avail_w - content_w) * 0.5).max(0.0);
    let top_pad = if tall { ((viewport_h - 620.0) * 0.16).clamp(14.0, 28.0) } else { 12.0 };

    ui.add_space(top_pad);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_space(side_pad);
        ui.allocate_ui_with_layout(vec2(content_w, ui.available_height().max(1.0)), Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;

            signed_out_banner(app, ui, content_w, tokens);
            removed_notice_banner(app, ui, content_w, tokens);
            hero_heading(ui, content_w, tall, tokens);
            if app.session.rooms.status.room.is_none() {
                ui.add_space(if tall { 10.0 } else { 8.0 });
                hero_quick_join(app, ui, content_w, tokens);
            } else {
                forget_quick_join_controls(ui.ctx());
                app.ui.komaphone.quick_join_error = None;
            }
            ui.add_space(if tall { 20.0 } else { 14.0 });
            hero_cards(app, ui, content_w, tall, tokens);
            ui.add_space(if tall { 22.0 } else { 14.0 });
            recent_artwork_strip(app, ui, content_w, tall, tokens);
            ui.add_space(10.0);
        });
    });
}

fn signed_out_banner(app: &mut PhotocraftApp, ui: &mut Ui, width: f32, tokens: &Tokens) {
    if is_signed_in_or_paired(app) {
        forget_rect(ui.ctx(), "home.banner.signIn");
        return;
    }
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.accent_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(1.0));
            ui.horizontal(|ui| {
                let (dot_rect, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                let p = ui.painter();
                p.circle_stroke(dot_rect.center(), 7.0, Stroke::new(1.2, tokens.accent));
                p.text(dot_rect.center(), egui::Align2::CENTER_CENTER, "i", FontId::proportional(11.0), tokens.accent);
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("Sign in with Google for Party Games & Shared Canvases — Solo Drawing works offline anytime")
                            .size(12.5)
                            .color(tokens.text),
                    )
                    .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let sign_in = primary_button(ui, "Sign in", tokens);
                    remember(ui, "home.banner.signIn", &sign_in);
                    if sign_in.clicked() {
                        open_sign_in_gate(app, None, None);
                    }
                });
            });
        });
    ui.add_space(14.0);
}

fn removed_notice_banner(app: &mut PhotocraftApp, ui: &mut Ui, width: f32, tokens: &Tokens) {
    let Some(message) = app.session.rooms.status.removed_notice.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned) else {
        forget_rect(ui.ctx(), "home.removed.dismiss");
        return;
    };
    let mut dismissed = false;
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.danger))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(1.0));
            ui.horizontal(|ui| {
                let (dot_rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 4.0, tokens.danger);
                ui.add_space(2.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let dismiss = secondary_button(ui, "Dismiss", tokens).on_hover_text("Dismiss removal notice");
                    remember(ui, "home.removed.dismiss", &dismiss);
                    if dismiss.clicked() {
                        dismissed = true;
                    }
                    let text_w = ui.available_width().max(40.0);
                    ui.allocate_ui_with_layout(vec2(text_w, 22.0), Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(RichText::new(&message).size(12.5).color(tokens.text)).truncate()).on_hover_text(&message);
                    });
                });
            });
        });
    if dismissed && let Err(error) = app.run("komaphone.room.dismissRemoved", json!({})) {
        app.ui.status = error;
        app.ui.status_error = true;
    }
    ui.add_space(12.0);
}

fn hero_heading(ui: &mut Ui, content_w: f32, tall: bool, tokens: &Tokens) {
    ui.allocate_ui_with_layout(vec2(content_w, 1.0), Layout::top_down(Align::Center), |ui| {
        ui.label(RichText::new("What will you draw today?").strong().size(if tall { 23.0 } else { 21.0 }).color(tokens.text));
    });
}

fn hero_quick_join(app: &mut PhotocraftApp, ui: &mut Ui, content_w: f32, tokens: &Tokens) {
    ui.allocate_ui_with_layout(vec2(content_w, 1.0), Layout::top_down(Align::Center), |ui| {
        let bar_w = content_w.min(540.0);
        let join_w = 72.0;
        let gap = 8.0;
        let input_w = (bar_w - join_w - gap).max(160.0);
        let mut submitted = false;

        ui.allocate_ui_with_layout(vec2(bar_w, 30.0), Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = gap;
            let input_resp = ui
                .add_sized(
                    [input_w, 28.0],
                    egui::TextEdit::singleline(app.ui.komaphone.quick_join.as_mut_string())
                        .hint_text("Paste invite code or komaphone:// link...")
                        .margin(Margin::symmetric(8, 5)),
                )
                .on_hover_text("Paste an invite code or komaphone:// link to join");
            remember(ui, "home.quickJoin.input", &input_resp);
            if input_resp.changed() {
                app.ui.komaphone.quick_join_error = None;
            }
            let focus_key = quick_join_focus_key();
            let was_focused = ui.ctx().data(|d| d.get_temp::<bool>(focus_key)).unwrap_or(false);
            if was_focused && input_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submitted = true;
            }
            let has_focus = input_resp.has_focus();
            ui.ctx().data_mut(|d| d.insert_temp(focus_key, has_focus));
            let join_resp = primary_button_sized(ui, "Join", vec2(join_w, 28.0), tokens);
            remember(ui, "home.quickJoin.submit", &join_resp);
            if join_resp.clicked() {
                submitted = true;
            }
        });

        if submitted {
            submit_quick_join(app);
        }

        if let Some(err) = &app.ui.komaphone.quick_join_error {
            ui.add_space(5.0);
            ui.label(RichText::new(err).size(12.0).color(tokens.danger));
        }
    });
}

/// Validate and submit the Home Hub quick-join bar without exposing raw invite secrets (`HIC-09`).
pub(crate) fn submit_quick_join(app: &mut PhotocraftApp) {
    let trimmed = app.ui.komaphone.quick_join.as_str().trim().to_owned();
    if trimmed.is_empty() {
        app.ui.komaphone.quick_join_error = Some("Paste an invite code or komaphone:// link to join.".into());
        return;
    }
    let result = if crate::file_open::is_komaphone_uri(&trimmed) {
        app.open_komaphone_uri(&trimmed)
    } else {
        if trimmed.len() > MAX_QUICK_JOIN_CODE_BYTES
            || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('#')
            || trimmed.contains('?')
            || trimmed.contains('@')
            || trimmed.contains("..")
            || !trimmed.bytes().all(|b| b.is_ascii_graphic())
        {
            app.ui.komaphone.quick_join_error = Some("Enter a valid invite code (no spaces) or komaphone:// link.".into());
            return;
        }
        let uri = format!("komaphone://join/{trimmed}");
        app.open_komaphone_uri(&uri)
    };
    match result {
        Ok(()) => {
            app.ui.komaphone.quick_join.clear();
            app.ui.komaphone.quick_join_error = None;
        }
        Err(err) => {
            // Defensive HIC-09 guard: never reflect raw user-supplied secret text back into UI state.
            let safe = if err.contains(&trimmed) { "Could not open that invite code or link. Check it and try again.".into() } else { err };
            app.ui.komaphone.quick_join_error = Some(safe);
        }
    }
}

fn hero_cards(app: &mut PhotocraftApp, ui: &mut Ui, content_w: f32, tall: bool, tokens: &Tokens) {
    let gap = 16.0;
    let card_w = ((content_w - gap * 2.0) / 3.0).max(160.0);
    let preview_h = if tall { 102.0 } else { 84.0 };
    let signed_in = is_signed_in_or_paired(app);
    let worlds_connected = app.session.worlds.connected();
    let has_open_docs = !app.session.documents().is_empty();
    let active_room = app.session.rooms.status.room.clone();
    let actor = app.session.rooms.status.profile.as_ref().map(|p| p.id);

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;

        // Card 1 — Party Game
        hero_card_shell(ui, card_w, tokens, |ui, inner_w| {
            let (preview_rect, _) = ui.allocate_exact_size(vec2(inner_w, preview_h), Sense::hover());
            paint_party_preview(ui.painter(), preview_rect, tokens);
            ui.add_space(9.0);
            if let Some(room) = active_room.as_ref() {
                let (badge_label, badge_dot) = party_phase_badge(room, tokens);
                card_heading(ui, "Party Game", badge_label, badge_dot, tokens);
                ui.add_space(4.0);
                let (roster_line, roster_tooltip) = party_roster_summary(room, actor);
                let detail_line = party_detail_summary(room, actor);
                party_status_subtitle(ui, inner_w, &roster_line, &roster_tooltip, &detail_line, room.phase == Phase::Archived, tokens);
                ui.add_space(10.0);
                forget_rect(ui.ctx(), "home.party.start");
                party_in_room_actions(app, ui, inner_w, room.phase == Phase::Archived, tokens);
            } else {
                let players_badge = format!("2–{} Players", photocraft_engine::party::MAX_PLAYERS);
                card_heading(ui, "Party Game", &players_badge, None, tokens);
                ui.add_space(4.0);
                card_subtitle(ui, inner_w, "Animation & Exquisite Corpse with friends.", tokens);
                ui.add_space(10.0);
                forget_rects(ui.ctx(), ["home.party.open", "home.party.leave"]);
                ui.horizontal(|ui| {
                    let start = primary_button(ui, "Start", tokens).on_hover_text("Create or join a private party game");
                    remember(ui, "home.room", &start);
                    remember(ui, "home.party.start", &start);
                    if start.clicked() {
                        if signed_in {
                            app.ui.rooms.open = true;
                        } else {
                            open_sign_in_gate(app, Some(PostSignInTarget::PartyGame { join_code: false }), None);
                        }
                    }
                });
            }
        });

        // Card 2 — Shared Canvases
        hero_card_shell(ui, card_w, tokens, |ui, inner_w| {
            let (preview_rect, _) = ui.allocate_exact_size(vec2(inner_w, preview_h), Sense::hover());
            paint_shared_preview(ui.painter(), preview_rect, tokens);
            ui.add_space(9.0);
            card_heading(ui, "Shared Canvases", "Co-op · Infinite Zoom", None, tokens);
            ui.add_space(4.0);
            card_subtitle(ui, inner_w, "Endless deep-zoom worlds with friends.", tokens);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let open_btn = primary_button(ui, "Open Canvases", tokens);
                remember(ui, "home.worlds", &open_btn);
                if open_btn.clicked() {
                    if worlds_connected {
                        crate::komaphone_world::open_shared(app);
                    } else {
                        open_sign_in_gate(app, Some(PostSignInTarget::SharedCanvases), None);
                    }
                }
            });
        });

        // Card 3 — Solo Drawing
        hero_card_shell(ui, card_w, tokens, |ui, inner_w| {
            let (preview_rect, _) = ui.allocate_exact_size(vec2(inner_w, preview_h), Sense::hover());
            paint_solo_preview(ui.painter(), preview_rect, tokens);
            ui.add_space(9.0);
            card_heading(ui, "Solo Drawing", "Local · Infinite Zoom", None, tokens);
            ui.add_space(4.0);
            card_subtitle(ui, inner_w, "Endless deep-zoom local canvases or fixed studio, offline anytime.", tokens);
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                let local_btn = primary_button(ui, "Open Canvases", tokens).on_hover_text("Open unlimited deep-zoom Local Canvases saved on this PC (offline)");
                remember(ui, "home.localWorlds", &local_btn);
                if local_btn.clicked() {
                    crate::komaphone_world::open_local(app);
                }
                let new_btn = compact_secondary_button(ui, "Fixed Studio", tokens).on_hover_text("Start a fixed-size raster drawing");
                remember(ui, "home.new", &new_btn);
                if new_btn.clicked() {
                    match app.run("komaphone.project.new", json!({})) {
                        Ok(_) => {
                            open_workroom(app);
                        }
                        Err(error) => {
                            app.ui.status = error;
                            app.ui.status_error = true;
                        }
                    }
                }
                if has_open_docs {
                    let resume_btn = compact_secondary_button(ui, "Resume Studio", tokens).on_hover_text("Return to your open fixed-size drawing");
                    remember(ui, "home.resume", &resume_btn);
                    if resume_btn.clicked() {
                        open_workroom(app);
                    }
                } else {
                    forget_rect(ui.ctx(), "home.resume");
                }
            });
        });
    });
}

fn hero_card_shell(ui: &mut Ui, card_w: f32, tokens: &Tokens, content: impl FnOnce(&mut Ui, f32)) {
    let pad_x = 12.0;
    let inner_w = (card_w - pad_x * 2.0).max(1.0);
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(pad_x as i8, 10))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                content(ui, inner_w);
            });
        });
}

fn card_heading(ui: &mut Ui, title: &str, badge: &str, dot: Option<Color32>, tokens: &Tokens) {
    let badge_text = if dot.is_some() { tokens.accessible_meta_on(tokens.field) } else { tokens.text_dim };
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).strong().size(15.0).color(tokens.text));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            egui::Frame::NONE
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.card_border))
                .corner_radius(CornerRadius::same(CHIP_RADIUS))
                .inner_margin(Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.spacing_mut().interact_size.y = 0.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if let Some(color) = dot {
                            let (dot_rect, _) = ui.allocate_exact_size(vec2(6.0, 6.0), Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 2.8, color);
                        }
                        ui.label(RichText::new(badge).size(10.5).color(badge_text));
                    });
                });
        });
    });
}

fn card_subtitle(ui: &mut Ui, width: f32, text: &str, tokens: &Tokens) {
    ui.allocate_ui_with_layout(vec2(width, 32.0), Layout::top_down(Align::Min), |ui| {
        ui.set_min_size(vec2(width, 32.0));
        ui.add(egui::Label::new(RichText::new(text).size(12.0).color(tokens.text_dim)).wrap());
    });
}

fn party_phase_badge(room: &RoomView, tokens: &Tokens) -> (&'static str, Option<Color32>) {
    match room.phase {
        Phase::Lobby => ("Lobby", Some(semantic_emerald(tokens))),
        Phase::Drawing => ("Drawing", Some(if room.paused.is_some() { tokens.warning } else { semantic_emerald(tokens) })),
        Phase::Transfer => ("Finishing", Some(tokens.warning)),
        Phase::Reveal => ("Finished", Some(tokens.accent)),
        Phase::Archived => ("Archived", None),
    }
}

fn party_roster_summary(room: &RoomView, actor: Option<ParticipantId>) -> (String, String) {
    let mut names: Vec<&str> = Vec::with_capacity(room.members.len().saturating_add(room.waiting.len()));
    let mut has_self = false;
    for member in room.members.iter().chain(room.waiting.iter()) {
        if actor == Some(member.participant.id) {
            has_self = true;
        } else {
            let name = member.participant.display_name.trim();
            if !name.is_empty() {
                names.push(name);
            }
        }
    }
    if has_self {
        names.insert(0, "You");
    }
    let prefix = if room.phase == Phase::Archived { "Archived room" } else { "In room" };
    if names.is_empty() {
        return (prefix.to_owned(), prefix.to_owned());
    }
    let full = format!("{prefix} · {}", names.join(", "));
    if let Some(overflow) = names.len().checked_sub(MAX_INLINE_ROSTER_NAMES).filter(|&n| n > 0) {
        let visible = names.get(..MAX_INLINE_ROSTER_NAMES).unwrap_or(&names).join(", ");
        (format!("{prefix} · {visible}, +{overflow} more"), full)
    } else {
        (full.clone(), full)
    }
}

fn party_detail_summary(room: &RoomView, actor: Option<ParticipantId>) -> String {
    if room.phase == Phase::Archived {
        return "Leave room to start or join another.".into();
    }
    if actor.is_some() && room.waiting.iter().any(|m| Some(m.participant.id) == actor) {
        return "Waiting for the next game.".into();
    }
    let mode = match room.mode {
        Mode::Animation { rotations } => format!("Animation · {rotations} {}", if rotations == 1 { "rotation" } else { "rotations" }),
        Mode::ExquisiteCorpse => "Exquisite Corpse".into(),
    };
    if room.paused.is_some() { format!("{mode} · Paused") } else { mode }
}

fn party_status_subtitle(ui: &mut Ui, width: f32, roster: &str, tooltip: &str, detail: &str, archived: bool, tokens: &Tokens) {
    let meta = tokens.accessible_meta_on(tokens.card);
    let roster_color = if archived { meta } else { tokens.text };
    ui.allocate_ui_with_layout(vec2(width, 32.0), Layout::top_down(Align::Min), |ui| {
        ui.set_min_size(vec2(width, 32.0));
        ui.spacing_mut().item_spacing.y = 1.0;
        ui.add(egui::Label::new(RichText::new(roster).size(12.0).color(roster_color)).truncate()).on_hover_text(tooltip);
        ui.add(egui::Label::new(RichText::new(detail).size(11.0).color(meta)).truncate());
    });
}

fn party_leave_button(app: &mut PhotocraftApp, ui: &mut Ui, archived: bool, tokens: &Tokens) {
    let leave_enabled = app.session.is_enabled("komaphone.room.leave");
    let leave_color = if leave_enabled { tokens.accessible_meta_on(tokens.card) } else { tokens.text_dim };
    let tip = if archived { "Leave this archived room" } else { "Leave the current party room" };
    let disabled_tip = if app.session.rooms.busy() { "Wait for pending room work to finish" } else { "Leave room is currently unavailable" };
    let mut leave = ui
        .add_enabled(
            leave_enabled,
            egui::Button::new(RichText::new("Leave room").size(12.0).color(leave_color))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(CHIP_RADIUS))
                .min_size(vec2(0.0, 28.0)),
        )
        .on_hover_text(tip)
        .on_disabled_hover_text(disabled_tip);
    if leave_enabled {
        leave = leave.on_hover_cursor(CursorIcon::PointingHand);
    }
    remember(ui, "home.party.leave", &leave);
    if leave.clicked()
        && let Err(error) = app.run("komaphone.room.leave", json!({}))
    {
        app.ui.status = error;
        app.ui.status_error = true;
    }
}

fn party_in_room_actions(app: &mut PhotocraftApp, ui: &mut Ui, inner_w: f32, archived: bool, tokens: &Tokens) {
    let draw_open = |app: &mut PhotocraftApp, ui: &mut Ui| {
        let open = primary_button(ui, "Open Party", tokens).on_hover_text("Return to your current party room");
        remember(ui, "home.room", &open);
        remember(ui, "home.party.open", &open);
        if open.clicked() {
            app.ui.rooms.open = true;
        }
    };
    if inner_w >= 210.0 {
        ui.horizontal(|ui| {
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing.x = 8.0;
            draw_open(app, ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                party_leave_button(app, ui, archived, tokens);
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
            draw_open(app, ui);
            party_leave_button(app, ui, archived, tokens);
        });
    }
}

fn recent_artwork_strip(app: &mut PhotocraftApp, ui: &mut Ui, content_w: f32, tall: bool, tokens: &Tokens) {
    ui.allocate_ui_with_layout(vec2(content_w, 24.0), Layout::left_to_right(Align::Center), |ui| {
        ui.label(RichText::new("Recent Artwork").strong().size(13.5).color(tokens.text));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let open_gallery = open_gallery_link_button(ui, tokens);
            remember(ui, "home.recent.openGallery", &open_gallery);
            if open_gallery.clicked() {
                crate::komaphone_gallery::open(app);
            }
        });
    });
    ui.add_space(8.0);

    let recent: Vec<(GalleryItem, GallerySection)> = app
        .session
        .gallery
        .items
        .iter()
        .filter_map(|item| {
            let section = item_section(app, item)?;
            (section != GallerySection::Trash).then(|| (item.clone(), section))
        })
        .take(4)
        .collect();

    if recent.is_empty() {
        for idx in 0..4 {
            forget_rect(ui.ctx(), &format!("home.recent.{idx}"));
        }
        egui::Frame::NONE
            .fill(tokens.card)
            .stroke(Stroke::new(1.0, tokens.card_border))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .inner_margin(Margin::symmetric(14, 14))
            .show(ui, |ui| {
                ui.set_width((content_w - 28.0).max(1.0));
                ui.label(RichText::new("No recent artwork yet — start a Solo Drawing or Party Game.").size(12.5).color(tokens.text_dim));
            });
        return;
    }

    for idx in recent.len()..4 {
        forget_rect(ui.ctx(), &format!("home.recent.{idx}"));
    }

    let gap = 12.0;
    let slot_w = ((content_w - gap * 3.0) / 4.0).max(120.0);
    let thumb_h = if tall { 92.0 } else { 72.0 };
    let mut missing_thumb: Option<(ProjectId, bool)> = None;
    let mut clicked_item: Option<(GalleryItem, GallerySection)> = None;

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (idx, (item, section)) in recent.iter().enumerate() {
            let tex = thumbnail_texture(app, ui.ctx(), &item.id, item.draft);
            if tex.is_none() && missing_thumb.is_none() && !app.session.gallery.thumbnails.contains_key(&(item.id, item.draft)) {
                missing_thumb = Some((item.id, item.draft));
            }
            let resp = recent_card(ui, slot_w, thumb_h, item, *section, tex.as_ref(), tokens);
            remember(ui, &format!("home.recent.{idx}"), &resp);
            if resp.clicked() {
                clicked_item = Some((item.clone(), *section));
            }
        }
    });

    if let Some((item, section)) = clicked_item {
        open_recent_item(app, &item, section);
    } else if let Some((entry, draft)) = missing_thumb
        && app.session.gallery.available()
        && !app.session.gallery.busy()
    {
        let _ = app.run("komaphone.gallery.thumbnail", json!({"entry": entry, "draft": draft}));
    }
}

fn recent_card(
    ui: &mut Ui,
    slot_w: f32,
    thumb_h: f32,
    item: &GalleryItem,
    section: GallerySection,
    tex: Option<&egui::TextureHandle>,
    tokens: &Tokens,
) -> Response {
    let pad = 8.0;
    let card_h = pad * 2.0 + thumb_h + 6.0 + 18.0 + 15.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(slot_w, card_h), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let hovered = resp.hovered();
    let fill = if resp.is_pointer_button_down_on() {
        tokens.pressed
    } else if hovered {
        tokens.hover
    } else {
        tokens.card
    };
    let border = if hovered { tokens.accent_border } else { tokens.card_border };
    ui.painter().rect(rect, CornerRadius::same(CARD_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);

    let inner = rect.shrink(pad);
    let thumb_rect = Rect::from_min_size(inner.min, vec2(inner.width(), thumb_h));
    ui.painter().rect(thumb_rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    if let Some(handle) = tex {
        let sz = handle.size_vec2();
        let draw_rect = if sz.x > 0.0 && sz.y > 0.0 {
            let scale = (thumb_rect.width() / sz.x).min(thumb_rect.height() / sz.y);
            Rect::from_center_size(thumb_rect.center(), sz * scale)
        } else {
            thumb_rect
        };
        ui.painter().image(handle.id(), draw_rect.shrink(1.0), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    } else {
        paint_recent_placeholder(ui.painter(), thumb_rect, section, item.kind.as_str(), tokens);
    }

    let text_top = thumb_rect.bottom() + 6.0;
    let text_rect = Rect::from_min_max(pos2(inner.left(), text_top), inner.max);
    let mut text_ui = ui.new_child(egui::UiBuilder::new().max_rect(text_rect).layout(Layout::top_down(Align::Min)));
    text_ui.set_clip_rect(text_rect);
    text_ui.spacing_mut().item_spacing.y = 1.0;
    let title = if item.title.trim().is_empty() { "Untitled drawing" } else { item.title.as_str() };
    text_ui.add(egui::Label::new(RichText::new(title).strong().size(12.5).color(tokens.text)).selectable(false).truncate());
    let meta = recent_metadata_label(item, section);
    text_ui.add(egui::Label::new(RichText::new(meta).size(11.0).color(tokens.text_dim)).selectable(false).truncate());

    resp.on_hover_text(format!("{} — {}", item.title, recent_kind_label(item, section)))
}

fn recent_kind_label(item: &GalleryItem, section: GallerySection) -> &'static str {
    match section {
        GallerySection::Saved => "Saved",
        GallerySection::Temp => "Draft",
        GallerySection::Completed => {
            if item.kind == "animation" {
                "Animation"
            } else {
                "Exquisite Corpse"
            }
        }
        GallerySection::Trash => "Trash",
    }
}

fn recent_metadata_label(item: &GalleryItem, section: GallerySection) -> String {
    let kind = recent_kind_label(item, section);
    if item.updated_at.trim().is_empty() {
        kind.into()
    } else {
        let compact = crate::komaphone_time::format_compact(&item.updated_at);
        format!("{kind} · {}", compact.display)
    }
}

fn open_recent_item(app: &mut PhotocraftApp, item: &GalleryItem, section: GallerySection) {
    match section {
        GallerySection::Completed => {
            app.ui.gallery.section = GallerySection::Completed;
            crate::komaphone_gallery::open(app);
            if !app.session.gallery.busy() {
                let _ = app.run("komaphone.gallery.open", json!({"entry": item.id, "draft": false}));
            }
        }
        GallerySection::Temp => match app.run("komaphone.project.open", json!({"project": item.id})) {
            Ok(_) => {
                app.ui.komaphone.home_open = false;
            }
            Err(error) => {
                app.ui.status = error;
                app.ui.status_error = true;
            }
        },
        GallerySection::Saved => {
            let result = if app.session.is_enabled("komaphone.gallery.openEditable") {
                app.run("komaphone.gallery.openEditable", json!({"entry": item.id}))
            } else {
                app.run("komaphone.project.open", json!({"project": item.id}))
            };
            match result {
                Ok(_) => {
                    app.ui.komaphone.home_open = false;
                }
                Err(error) => {
                    app.ui.status = error;
                    app.ui.status_error = true;
                }
            }
        }
        GallerySection::Trash => {
            app.ui.gallery.section = GallerySection::Trash;
            crate::komaphone_gallery::open(app);
        }
    }
}

fn quiet_footer(app: &mut PhotocraftApp, ui: &mut Ui, rect: Rect, tokens: &Tokens) {
    ui.painter().rect_filled(rect, 0.0, tokens.chrome);
    ui.painter().hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0, tokens.separator));

    let inner = rect.shrink2(vec2(12.0, 0.0));
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        let import_cmd = if app.session.documents().is_empty() { "file.open" } else { "file.placeEmbedded" };
        let import_enabled = menus::is_enabled(app, import_cmd);
        let import_btn = ui
            .add_enabled(
                import_enabled,
                egui::Button::new(RichText::new("Import File").size(12.0).color(tokens.text_dim))
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(CHIP_RADIUS)),
            )
            .on_hover_text("Import an image or file");
        remember(ui, "file.placeEmbedded", &import_btn);
        if import_btn.clicked()
            && let Err(error) = menus::invoke(app, ui.ctx(), import_cmd, json!({}))
        {
            app.ui.status = error;
            app.ui.status_error = true;
        }

        if menus::is_enabled(app, "help.checkForUpdates") {
            footer_dot(ui, tokens);
            let updates_btn = quiet_link_button(ui, "Check for updates", tokens);
            remember(ui, "home.updates", &updates_btn);
            if updates_btn.clicked()
                && let Err(error) = menus::invoke(app, ui.ctx(), "help.checkForUpdates", json!({}))
            {
                app.ui.status = error;
                app.ui.status_error = true;
            }
        } else {
            forget_rect(ui.ctx(), "home.updates");
        }

        footer_dot(ui, tokens);
        ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11.5).color(tokens.text_dim));

        if !app.ui.status.is_empty() && ui.available_width() > 220.0 {
            footer_dot(ui, tokens);
            let color = if app.ui.status_error { tokens.danger } else { tokens.text_dim };
            let status_budget = (ui.available_width() - 132.0).max(40.0);
            ui.allocate_ui_with_layout(vec2(status_budget, rect.height()), Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(&app.ui.status).size(11.5).color(color)).truncate()).on_hover_text(&app.ui.status);
            });
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let adv_btn = quiet_link_button(ui, "Advanced Editor", tokens).on_hover_text("Switch to the full Komaphone advanced editor workspace");
            remember(ui, "workspace.advanced", &adv_btn);
            if adv_btn.clicked() {
                app.ui.komaphone.enabled = false;
            }
        });
    });
}

fn footer_dot(ui: &mut Ui, tokens: &Tokens) {
    ui.label(RichText::new("·").size(12.0).color(tokens.text_dim));
}

fn offline_ready_chip(ui: &mut Ui, tokens: &Tokens) {
    let emerald = semantic_emerald(tokens);
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap("Offline ready".into(), font, tokens.text_dim);
    let pad_x = 8.0;
    let pad_y = 4.0;
    let dot_d = 7.0;
    let gap = 5.0;
    let size = vec2(pad_x * 2.0 + dot_d + gap + galley.size().x, (pad_y * 2.0 + galley.size().y).max(22.0));
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        let dot_center = pos2(rect.left() + pad_x + dot_d * 0.5, rect.center().y);
        p.circle_filled(dot_center, 3.2, emerald);
        let text_pos = pos2(rect.left() + pad_x + dot_d + gap, rect.center().y - galley.size().y * 0.5);
        p.galley(text_pos, galley, tokens.text_dim);
    }
    resp.on_hover_text("Solo Drawing works offline anytime");
}

fn primary_button(ui: &mut Ui, label: &str, tokens: &Tokens) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).strong().size(12.5).color(tokens.primary_text))
            .fill(tokens.primary_bg)
            .stroke(Stroke::new(1.0, tokens.primary_bg))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .min_size(vec2(0.0, 28.0)),
    )
}

fn primary_button_sized(ui: &mut Ui, label: &str, size: Vec2, tokens: &Tokens) -> Response {
    ui.add_sized(
        size,
        egui::Button::new(RichText::new(label).strong().size(12.5).color(tokens.primary_text))
            .fill(tokens.primary_bg)
            .stroke(Stroke::new(1.0, tokens.primary_bg))
            .corner_radius(CornerRadius::same(CARD_RADIUS)),
    )
}

fn secondary_button(ui: &mut Ui, label: &str, tokens: &Tokens) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(12.5).color(tokens.text))
            .fill(tokens.field)
            .stroke(Stroke::new(1.0, tokens.field_border))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .min_size(vec2(0.0, 28.0)),
    )
}

fn compact_secondary_button(ui: &mut Ui, label: &str, tokens: &Tokens) -> Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = vec2(7.0, 4.0);
        ui.add(
            egui::Button::new(RichText::new(label).size(11.5).color(tokens.text))
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.field_border))
                .corner_radius(CornerRadius::same(CARD_RADIUS))
                .min_size(vec2(0.0, 28.0)),
        )
    })
    .inner
}

fn quiet_link_button(ui: &mut Ui, label: &str, tokens: &Tokens) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(tokens.text_dim))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(CHIP_RADIUS)),
    )
}

/// `"Open Gallery"` link with a vector right-arrow painted via `ui.painter()` so it stays crisp
/// at any DPI and avoids Unicode arrow glyphs (`U+2192`) absent from default test fonts.
fn open_gallery_link_button(ui: &mut Ui, tokens: &Tokens) -> Response {
    let pad = egui::vec2(6.0, 3.0);
    let arrow_w = 10.0;
    let gap = 4.0;
    let galley = ui.painter().layout_no_wrap("Open Gallery".into(), FontId::proportional(12.0), tokens.text_dim);
    let size = vec2(pad.x * 2.0 + galley.size().x + gap + arrow_w, (pad.y * 2.0 + galley.size().y).max(22.0));
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        if resp.hovered() {
            ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let ink = if resp.hovered() { tokens.text } else { tokens.text_dim };
        let cy = rect.center().y;
        let text_pos = pos2(rect.left() + pad.x, cy - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, ink);
        let x0 = rect.right() - pad.x - arrow_w + 1.5;
        let x1 = rect.right() - pad.x - 1.5;
        let stroke = Stroke::new(1.2, ink);
        ui.painter().line_segment([pos2(x0, cy), pos2(x1, cy)], stroke);
        ui.painter().line(vec![pos2(x1 - 3.0, cy - 3.0), pos2(x1, cy), pos2(x1 - 3.0, cy + 3.0)], stroke);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Open Gallery"));
    resp
}

// ------------------------------------------------------------------ Matte vector emblem & previews

fn paper_surface(tokens: &Tokens) -> Color32 {
    if tokens.kind.is_dark() { Color32::from_rgb(0xEC, 0xEC, 0xE8) } else { Color32::WHITE }
}

fn ink_color() -> Color32 {
    Color32::from_rgb(0x2A, 0x2D, 0x34)
}

fn paint_emblem(painter: &egui::Painter, rect: Rect, tokens: &Tokens) {
    painter.rect(rect, CornerRadius::same(CARD_RADIUS), tokens.field, Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.34;
    // Matte geometric brush nib + frame corner mark.
    painter.line_segment([pos2(c.x - r * 0.75, c.y + r * 0.75), pos2(c.x + r * 0.65, c.y - r * 0.65)], Stroke::new(2.2, tokens.accent));
    painter.circle_filled(pos2(c.x - r * 0.75, c.y + r * 0.75), 2.1, tokens.text);
    painter.line_segment([pos2(c.x - r * 0.8, c.y - r * 0.7), pos2(c.x - r * 0.2, c.y - r * 0.7)], Stroke::new(1.3, tokens.text_dim));
    painter.line_segment([pos2(c.x - r * 0.8, c.y - r * 0.7), pos2(c.x - r * 0.8, c.y - r * 0.1)], Stroke::new(1.3, tokens.text_dim));
}

fn paint_party_preview(painter: &egui::Painter, rect: Rect, tokens: &Tokens) {
    painter.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let inner = rect.shrink2(vec2(12.0, 10.0));
    let gap = 10.0;
    let frame_w = ((inner.width() - gap * 2.0) / 3.0).max(20.0);
    let frame_h = inner.height().max(20.0);
    let paper = paper_surface(tokens);
    let ink = ink_color();
    let frame_border = Stroke::new(1.0, tokens.card_border);

    for i in 0..3 {
        let x0 = inner.left() + (frame_w + gap) * i as f32;
        let fr = Rect::from_min_size(pos2(x0, inner.top()), vec2(frame_w, frame_h));
        painter.rect(fr, CornerRadius::same(2), paper, frame_border, StrokeKind::Inside);
        let c = fr.center();
        let s = fr.height().min(fr.width()) * 0.32;
        match i {
            0 => {
                // Frame 1: character head sketch
                painter.circle_stroke(pos2(c.x, c.y - s * 0.1), s * 0.65, Stroke::new(1.5, ink));
                painter.circle_filled(pos2(c.x - s * 0.22, c.y - s * 0.15), 1.6, ink);
                painter.circle_filled(pos2(c.x + s * 0.22, c.y - s * 0.15), 1.6, ink);
                painter
                    .line(vec![pos2(c.x - s * 0.22, c.y + s * 0.18), pos2(c.x, c.y + s * 0.30), pos2(c.x + s * 0.22, c.y + s * 0.18)], Stroke::new(1.4, ink));
            }
            1 => {
                // Frame 2: torso + 24 px seam band cue
                let seam_y = fr.top() + (fr.height() * 0.24).max(8.0);
                painter.hline(fr.left() + 3.0..=fr.right() - 3.0, seam_y, Stroke::new(1.2, tokens.accent));
                let body = Rect::from_center_size(pos2(c.x, c.y + s * 0.12), vec2(s * 1.1, s * 1.0));
                painter.rect_stroke(body, CornerRadius::same(3), Stroke::new(1.5, ink), StrokeKind::Middle);
                painter.line_segment([pos2(body.left(), body.top() + 4.0), pos2(body.left() - s * 0.45, body.center().y)], Stroke::new(1.4, ink));
                painter.line_segment([pos2(body.right(), body.top() + 4.0), pos2(body.right() + s * 0.45, body.center().y)], Stroke::new(1.4, ink));
            }
            _ => {
                // Frame 3: playful stride / animation arc
                painter.line(
                    vec![pos2(c.x - s * 0.45, c.y - s * 0.45), pos2(c.x - s * 0.22, c.y + s * 0.28), pos2(c.x - s * 0.55, c.y + s * 0.42)],
                    Stroke::new(1.5, ink),
                );
                painter.line(
                    vec![pos2(c.x + s * 0.35, c.y - s * 0.45), pos2(c.x + s * 0.22, c.y + s * 0.28), pos2(c.x + s * 0.58, c.y + s * 0.42)],
                    Stroke::new(1.5, ink),
                );
                painter.line(
                    vec![pos2(c.x - s * 0.65, c.y - s * 0.05), pos2(c.x, c.y - s * 0.25), pos2(c.x + s * 0.65, c.y - s * 0.05)],
                    Stroke::new(1.2, tokens.accent),
                );
            }
        }
        if i < 2 {
            let dot_x = fr.right() + gap * 0.5;
            painter.circle_filled(pos2(dot_x, c.y), 1.8, tokens.text_dim);
        }
    }
}

fn paint_shared_preview(painter: &egui::Painter, rect: Rect, tokens: &Tokens) {
    painter.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let canvas = rect.shrink2(vec2(10.0, 8.0));
    let paper = paper_surface(tokens);
    let ink = ink_color();
    painter.rect(canvas, CornerRadius::same(2), paper, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    // Subtle spatial zoom grid lines.
    let grid = Color32::from_rgba_unmultiplied(120, 128, 138, 45);
    let cols = 5;
    for i in 1..cols {
        let x = canvas.left() + canvas.width() * (i as f32 / cols as f32);
        painter.vline(x, canvas.y_range(), Stroke::new(0.8, grid));
    }
    let mid_y = canvas.center().y;
    painter.hline(canvas.x_range(), mid_y, Stroke::new(0.8, grid));

    // Shared strokes at two scales.
    let w = canvas.width();
    let h = canvas.height();
    painter.line(
        vec![
            pos2(canvas.left() + w * 0.10, canvas.top() + h * 0.68),
            pos2(canvas.left() + w * 0.26, canvas.top() + h * 0.34),
            pos2(canvas.left() + w * 0.44, canvas.top() + h * 0.58),
            pos2(canvas.left() + w * 0.64, canvas.top() + h * 0.28),
        ],
        Stroke::new(1.8, ink),
    );
    painter.line(
        vec![
            pos2(canvas.left() + w * 0.34, canvas.top() + h * 0.72),
            pos2(canvas.left() + w * 0.54, canvas.top() + h * 0.48),
            pos2(canvas.left() + w * 0.80, canvas.top() + h * 0.62),
        ],
        Stroke::new(1.6, tokens.accent),
    );

    // Matte collaborator cursor tags ("Alice" and "Bob").
    let alice_pos = pos2(canvas.left() + w * 0.24, canvas.top() + h * 0.22);
    paint_peer_tag(painter, alice_pos, "Alice", tokens.accent, tokens);
    let bob_pos = pos2(canvas.left() + w * 0.68, canvas.top() + h * 0.60);
    paint_peer_tag(painter, bob_pos, "Bob", semantic_emerald(tokens), tokens);
}

fn paint_peer_tag(painter: &egui::Painter, anchor: Pos2, name: &str, dot_color: Color32, tokens: &Tokens) {
    let tag_rect = Rect::from_min_size(anchor, vec2(44.0, 15.0));
    painter.rect(tag_rect, CornerRadius::same(3), tokens.chrome, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    painter.circle_filled(pos2(tag_rect.left() + 6.5, tag_rect.center().y), 2.5, dot_color);
    painter.text(pos2(tag_rect.left() + 12.0, tag_rect.center().y), egui::Align2::LEFT_CENTER, name, FontId::proportional(9.5), tokens.text);
}

fn paint_solo_preview(painter: &egui::Painter, rect: Rect, tokens: &Tokens) {
    painter.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let inner = rect.shrink2(vec2(14.0, 8.0));
    let sheet_w = (inner.width() * 0.76).max(40.0);
    let sheet = Rect::from_center_size(inner.center(), vec2(sheet_w, inner.height()));
    let paper = paper_surface(tokens);
    let ink = ink_color();
    painter.rect(sheet, CornerRadius::same(2), paper, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    // Clean expressive studio ink stroke on paper.
    let w = sheet.width();
    let h = sheet.height();
    let pts = [
        pos2(sheet.left() + w * 0.16, sheet.top() + h * 0.64),
        pos2(sheet.left() + w * 0.34, sheet.top() + h * 0.28),
        pos2(sheet.left() + w * 0.56, sheet.top() + h * 0.56),
        pos2(sheet.left() + w * 0.80, sheet.top() + h * 0.30),
    ];
    painter.line(pts.to_vec(), Stroke::new(2.2, ink));
    painter.line(
        vec![pos2(sheet.left() + w * 0.26, sheet.top() + h * 0.76), pos2(sheet.left() + w * 0.68, sheet.top() + h * 0.74)],
        Stroke::new(1.4, tokens.accent),
    );

    // Quiet matte swatch strip along the left edge of the desk.
    let swatches = [ink, tokens.accent, Color32::from_rgb(0xC0, 0x6C, 0x54), semantic_emerald(tokens)];
    let sw_size = 7.0;
    let sw_gap = 3.0;
    let start_y = inner.center().y - ((sw_size * 4.0 + sw_gap * 3.0) * 0.5);
    let sw_x = rect.left() + 6.0;
    for (i, color) in swatches.iter().enumerate() {
        let r = Rect::from_min_size(pos2(sw_x, start_y + (sw_size + sw_gap) * i as f32), vec2(sw_size, sw_size));
        painter.rect(r, CornerRadius::same(2), *color, Stroke::new(0.8, tokens.card_border), StrokeKind::Inside);
    }
}

fn paint_recent_placeholder(painter: &egui::Painter, rect: Rect, section: GallerySection, kind: &str, tokens: &Tokens) {
    let sheet = Rect::from_center_size(rect.center(), vec2((rect.width() * 0.42).min(56.0), (rect.height() * 0.66).min(42.0)));
    painter.rect(sheet, CornerRadius::same(2), paper_surface(tokens), Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let ink = ink_color();
    let c = sheet.center();
    match (section, kind) {
        (GallerySection::Completed, "animation") => {
            painter.line(
                vec![pos2(c.x - 5.0, c.y - 6.0), pos2(c.x + 7.0, c.y), pos2(c.x - 5.0, c.y + 6.0), pos2(c.x - 5.0, c.y - 6.0)],
                Stroke::new(1.4, tokens.accent),
            );
        }
        (GallerySection::Completed, _) => {
            painter.hline(sheet.left() + 4.0..=sheet.right() - 4.0, c.y - 4.0, Stroke::new(1.1, tokens.accent));
            painter.hline(sheet.left() + 4.0..=sheet.right() - 4.0, c.y + 4.0, Stroke::new(1.1, tokens.accent));
        }
        _ => {
            painter.line(vec![pos2(sheet.left() + 7.0, c.y + 5.0), pos2(c.x, c.y - 5.0), pos2(sheet.right() - 7.0, c.y + 2.0)], Stroke::new(1.5, ink));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::komaphone_workspace::{self, control_rect, is_home_active, open_home, open_workroom};
    use crate::theme::ThemeKind;
    use egui::{Event, PointerButton};
    use photocraft_engine::Session;
    use photocraft_engine::gallery::GalleryItem;
    use photocraft_engine::rooms::media::RoomImage;
    use std::sync::Arc;

    fn sample_item(n: u64, title: &str, kind: &str, draft: bool, trashed: bool) -> GalleryItem {
        GalleryItem {
            id: ProjectId::new(&format!("{n:032x}")).unwrap(),
            title: title.into(),
            kind: kind.into(),
            authors: vec!["You".into()],
            updated_at: "2026-12-15T12:00:00Z".into(),
            favorite: false,
            trashed,
            complete: true,
            draft,
            revision: 1,
            state: "Saved".into(),
            source_projects: vec![],
            saved_matches_head: false,
            has_saved_copy: false,
            has_unsaved_edits: false,
            untouched_blank: false,
            covered_by_game: false,
        }
    }

    fn run_home_frame(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, events: Vec<Event>) {
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), events, ..Default::default() }, |ui| {
            komaphone_workspace::chrome(app, ui);
            let t = Tokens::get(ui.ctx());
            egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas)).show(ui, |ui| {
                if is_home_active(app) {
                    komaphone_workspace::home(app, ui);
                } else {
                    crate::canvas::document_area(app, ui);
                }
            });
        });
        out.textures_delta.clear();
    }

    fn click_control(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, id: &str) {
        run_home_frame(app, ctx, size, vec![]);
        let rect = control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}`"));
        let pos = rect.center();
        run_home_frame(
            app,
            ctx,
            size,
            vec![Event::PointerMoved(pos), Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() }],
        );
        run_home_frame(app, ctx, size, vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
        run_home_frame(app, ctx, size, vec![]);
    }

    #[test]
    fn quick_join_input_is_redacted_in_debug_and_excluded_from_serde() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        let secret = "SECRET-INVITE-99887766";
        app.ui.komaphone.quick_join.set(format!("komaphone://join/{secret}"));

        let dbg_ws = format!("{:?}", app.ui.komaphone);
        let dbg_ui = format!("{:?}", app.ui);
        let json_ui = serde_json::to_string(&app.ui).unwrap();

        assert!(!dbg_ws.contains(secret), "WorkspaceState Debug must redact quick_join");
        assert!(dbg_ws.contains("<redacted>"));
        assert!(!dbg_ui.contains(secret), "UiState Debug must redact quick_join");
        assert!(!json_ui.contains(secret), "UiState serde must skip quick_join");
    }

    #[test]
    fn quick_join_validation_rejects_empty_and_whitespace_without_leaking_input() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        submit_quick_join(&mut app);
        assert_eq!(app.ui.komaphone.quick_join_error.as_deref(), Some("Paste an invite code or komaphone:// link to join."));

        let secret_bad = "BAD SECRET WITH SPACES 12345";
        app.ui.komaphone.quick_join.set(secret_bad);
        submit_quick_join(&mut app);
        let err = app.ui.komaphone.quick_join_error.as_deref().unwrap();
        assert!(!err.contains("12345"), "error must never echo raw secret input");
    }

    #[test]
    fn home_hub_suppresses_drawing_chrome_and_fits_without_clipping_at_1280_and_1600() {
        for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
            let mut app = PhotocraftApp::new(Session::new(), Default::default());
            app.ui.komaphone.enabled = true;
            app.custom_titlebar = true;
            app.session.gallery.items = vec![
                sample_item(1, "Weekend Sketch", "project", false, false),
                sample_item(2, "Bouncing Slime", "animation", false, false),
                sample_item(3, "Temp Study", "project", true, false),
                sample_item(4, "Robot Corpse", "creature", false, false),
                sample_item(5, "Trashed Entry", "project", false, true),
            ];
            let thumb = Arc::new(RoomImage { width: 8, height: 8, rgba: vec![200; 256] });
            app.session.gallery.thumbnails.insert((app.session.gallery.items[0].id, false), thumb);

            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            run_home_frame(&mut app, &ctx, size, vec![]);
            run_home_frame(&mut app, &ctx, size, vec![]);

            assert!(is_home_active(&app));
            let viewport = Rect::from_min_size(Pos2::ZERO, size);

            // Every Home Hub control must be present and completely unclipped inside the viewport.
            for id in [
                "home.gallery",
                "workspace.gallery",
                "account.pill",
                "komaphone.account.pill",
                "home.banner.signIn",
                "home.quickJoin.input",
                "home.quickJoin.submit",
                "home.room",
                "home.party.start",
                "home.worlds",
                "home.localWorlds",
                "home.new",
                "home.recent.openGallery",
                "home.recent.0",
                "home.recent.1",
                "home.recent.2",
                "home.recent.3",
                "file.placeEmbedded",
                "workspace.advanced",
            ] {
                let rect = control_rect(&ctx, id).unwrap_or_else(|| panic!("missing `{id}` at {size:?}"));
                assert!(viewport.contains_rect(rect), "control `{id}` clipped at {size:?}: {rect:?}");
            }

            // Account pill must stay clear of Windows caption buttons (3 * 46 = 138 px).
            let pill_rect = control_rect(&ctx, "account.pill").unwrap();
            assert!(pill_rect.right() <= size.x - 138.0, "account pill overlaps caption buttons at {size:?}: {pill_rect:?}");

            // Zero drawing studio controls or hit-rects may linger on Home Hub.
            for forbidden in [
                "tool.Brush",
                "tool.Pencil",
                "tool.Eraser",
                "layers.menu",
                "edit.undo",
                "edit.redo",
                "workspace.workroom",
                "workspace.room",
                "home.canvases",
                "home.party.create",
                "home.party.join",
                "home.party.open",
                "home.party.leave",
                "workspace.canvases",
                "workspace.worlds",
                "workspace.saveToGallery",
                "workspace.zoom",
                "workspace.dimensions",
            ] {
                assert!(control_rect(&ctx, forbidden).is_none(), "stale drawing control `{forbidden}` leaked onto Home Hub");
            }
        }
    }

    #[test]
    fn open_home_preserves_open_drawing_and_new_doc_auto_exits_home() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        app.custom_titlebar = true;
        app.run("file.new", json!({"width": 256, "height": 256, "background": "white"})).unwrap();
        let first_doc = app.session.active().unwrap().doc.id;

        let ctx = egui::Context::default();
        let size = vec2(1280.0, 720.0);
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        run_home_frame(&mut app, &ctx, size, vec![]);
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(!is_home_active(&app));

        // Every Solo Drawing header button + account pill must fit cleanly at 1280x720 with caption buttons!
        let viewport = Rect::from_min_size(Pos2::ZERO, size);
        for id in [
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
        ] {
            let rect = control_rect(&ctx, id).unwrap_or_else(|| panic!("missing header control `{id}`"));
            assert!(viewport.contains_rect(rect), "header control `{id}` clipped at 1280x720: {rect:?}");
        }
        let adv_rect = control_rect(&ctx, "workspace.advanced").unwrap();
        let pill_rect = control_rect(&ctx, "account.pill").unwrap();
        assert!(adv_rect.right() < pill_rect.left(), "header left buttons overlap account pill: adv={adv_rect:?}, pill={pill_rect:?}");
        assert!(pill_rect.right() <= size.x - 138.0, "header account pill overlaps Windows caption buttons: {pill_rect:?}");

        // Clicking `← Home` opens Home Hub WITHOUT closing the open drawing.
        click_control(&mut app, &ctx, size, "workspace.home");
        assert!(is_home_active(&app));
        assert_eq!(app.session.documents().len(), 1);
        assert_eq!(app.session.active().unwrap().doc.id, first_doc);
        assert!(control_rect(&ctx, "home.resume").is_some(), "Home offers Resume Drawing when a doc is open");
        assert!(control_rect(&ctx, "tool.Brush").is_none(), "Drawing tools cleared after returning Home");

        // Resume Drawing returns straight to Solo Drawing.
        click_control(&mut app, &ctx, size, "home.resume");
        assert!(!is_home_active(&app));
        assert_eq!(app.session.active().unwrap().doc.id, first_doc);

        // Return Home again, then open a NEW document via engine command -> auto-clears home_open!
        assert!(open_home(&mut app));
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(is_home_active(&app));
        app.run("file.new", json!({"width": 128, "height": 128, "background": "white"})).unwrap();
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(!app.ui.komaphone.home_open, "new active document must auto-clear home_open");
        assert!(!is_home_active(&app));
        assert!(open_workroom(&mut app));
    }

    #[test]
    fn signed_out_cards_open_sign_in_gate_and_signed_in_hides_banner() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        let ctx = egui::Context::default();
        let size = vec2(1280.0, 720.0);
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);

        // Signed out: clicking Party Game Start opens inline sign-in gate.
        click_control(&mut app, &ctx, size, "home.party.start");
        assert!(app.ui.account.modal_open);
        assert_eq!(app.ui.account.post_sign_in, Some(PostSignInTarget::PartyGame { join_code: false }));
        assert!(!app.ui.rooms.open);
        assert!(control_rect(&ctx, "home.party.create").is_none());
        assert!(control_rect(&ctx, "home.party.join").is_none());

        // Signed out: clicking Shared Canvases opens inline sign-in gate with SharedCanvases.
        app.ui.account.modal_open = false;
        click_control(&mut app, &ctx, size, "home.worlds");
        assert!(app.ui.account.modal_open);
        assert_eq!(app.ui.account.post_sign_in, Some(PostSignInTarget::SharedCanvases));
        assert!(!app.ui.world.open);

        // Signed in: banner disappears and its hit-rect is forgotten.
        app.session.rooms.status.paired = true;
        app.session.rooms.status.signed_in = true;
        run_home_frame(&mut app, &ctx, size, vec![]);
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(control_rect(&ctx, "home.banner.signIn").is_none(), "signed-out banner must hide when paired/signed in");
    }

    #[test]
    fn home_hub_renders_cleanly_across_all_themes() {
        let size = vec2(1280.0, 720.0);
        for kind in ThemeKind::ALL {
            let mut app = PhotocraftApp::new(Session::new(), Default::default());
            app.ui.komaphone.enabled = true;
            app.ui.theme = kind;
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            run_home_frame(&mut app, &ctx, size, vec![]);
            assert!(control_rect(&ctx, "home.new").is_some(), "theme {kind:?} failed to render Home Hub");
        }
    }

    #[test]
    fn home_recent_thumbnail_textures_stay_alive_on_home_and_prune_on_exit() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        let item = sample_item(42, "Sketch", "project", false, false);
        let id = item.id;
        app.session.gallery.items = vec![item];
        app.session.gallery.thumbnails.insert((id, false), Arc::new(RoomImage { width: 4, height: 4, rgba: vec![180; 64] }));

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        assert!(is_home_active(&app));
        let first = thumbnail_texture(&app, &ctx, &id, false).expect("thumbnail created on Home");
        crate::komaphone_gallery::prune_textures(&app, &ctx);
        let second = thumbnail_texture(&app, &ctx, &id, false).expect("thumbnail preserved while Home active");
        assert_eq!(first.id(), second.id(), "cached texture handle must survive prune while Home Hub is active");

        // Opening a drawing exits Home Hub and prune_textures releases the Home thumbnail cache.
        app.run("file.new", json!({"width": 64, "height": 64, "background": "white"})).unwrap();
        assert!(!is_home_active(&app));
        crate::komaphone_gallery::prune_textures(&app, &ctx);
        let home_keys = ctx.data(|data| data.get_temp::<Vec<egui::Id>>(egui::Id::unique("home-gallery-texture-keys")));
        assert!(home_keys.is_none());
        // Returning to Home Hub reloads cleanly if still in thumbnails, or yields None if evicted by privacy guard.
        app.session.gallery.thumbnails.clear();
        assert!(open_home(&mut app));
        crate::komaphone_gallery::prune_textures(&app, &ctx);
        assert!(thumbnail_texture(&app, &ctx, &id, false).is_none());
    }

    #[test]
    fn local_canvas_header_fits_1280_and_home_button_returns_cleanly() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        app.custom_titlebar = true;
        app.run("file.new", json!({"width": 128, "height": 128, "background": "white"})).unwrap();
        crate::komaphone_canvas::open(&mut app);
        assert!(app.ui.canvas.open);

        let ctx = egui::Context::default();
        let size = vec2(1280.0, 720.0);
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let run_canvas = |app: &mut PhotocraftApp, events: Vec<Event>| {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), events, ..Default::default() }, |ui| {
                if app.ui.canvas.open {
                    crate::komaphone_canvas::show(app, ui);
                } else {
                    komaphone_workspace::chrome(app, ui);
                    egui::CentralPanel::default().show(ui, |ui| komaphone_workspace::home(app, ui));
                }
            });
            out.textures_delta.clear();
        };

        run_canvas(&mut app, vec![]);
        run_canvas(&mut app, vec![]);
        let viewport = Rect::from_min_size(Pos2::ZERO, size);
        for id in ["canvas.home", "canvas.return", "workspace.workroom", "canvas.shared", "account.pill"] {
            let rect = control_rect(&ctx, id).unwrap_or_else(|| panic!("missing canvas header control `{id}`"));
            assert!(viewport.contains_rect(rect), "canvas control `{id}` clipped: {rect:?}");
        }
        let shared = control_rect(&ctx, "canvas.shared").unwrap();
        let pill = control_rect(&ctx, "account.pill").unwrap();
        assert!(shared.right() < pill.left(), "canvas controls overlap account pill");
        assert!(pill.right() <= size.x - 138.0, "canvas account pill overlaps Windows caption buttons");

        // Click `← Home` -> closes canvas and activates Home Hub without closing the solo drawing.
        let pos = control_rect(&ctx, "canvas.home").unwrap().center();
        run_canvas(
            &mut app,
            vec![Event::PointerMoved(pos), Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() }],
        );
        run_canvas(&mut app, vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
        run_canvas(&mut app, vec![]);
        assert!(!app.ui.canvas.open);
        assert!(is_home_active(&app));
        assert_eq!(app.session.documents().len(), 1);
    }

    #[test]
    fn home_hub_renders_without_missing_glyphs_under_default_egui_fonts() {
        // Ensures no Unicode glyph missing from default egui fonts (`Ubuntu-Light`) can panic
        // headless kittest suites that do not call `PhotocraftApp::setup_context`.
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        let ctx = egui::Context::default();
        let size = vec2(1280.0, 720.0);
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), ..Default::default() }, |ui| {
            crate::komaphone_home::top_bar(&mut app, ui);
            egui::CentralPanel::default().show(ui, |ui| crate::komaphone_home::show(&mut app, ui));
        });
        out.textures_delta.clear();
        assert!(control_rect(&ctx, "home.new").is_some());
        assert!(control_rect(&ctx, "home.recent.openGallery").is_some());
    }

    #[test]
    fn quick_join_signed_out_preserves_deep_link_through_prune_and_resumes_shared_canvases() {
        for input in ["ABCD-EFGH", "komaphone://join/ABCD-EFGH?endpoint=https://komaphone.tedsoftware.org"] {
            let mut app = PhotocraftApp::new(Session::new(), Default::default());
            app.ui.komaphone.enabled = true;
            app.run("file.new", json!({"width": 128, "height": 128, "background": "white"})).unwrap();
            assert!(open_home(&mut app));
            assert!(app.ui.komaphone.home_open);

            app.ui.komaphone.quick_join.set(input);
            submit_quick_join(&mut app);

            assert!(app.ui.komaphone.quick_join.is_empty(), "quick_join cleared after accepting `{input}`");
            assert!(app.ui.komaphone.quick_join_error.is_none());
            assert!(app.ui.account.modal_open, "signed-out quick-join opens inline sign-in gate");
            assert_eq!(app.ui.account.post_sign_in, Some(PostSignInTarget::DeepLinkInvite));
            assert!(!app.ui.world.open, "must not strand user on disconnected Shared Canvases");
            assert_eq!(app.ui.world.pending_deep_link.as_ref().map(|d| d.code_or_token.as_str()), Some("ABCD-EFGH"));

            // Completing sign-in triggers `None -> Some(account)` inside prune/sync_account_transition,
            // which MUST preserve `pending_deep_link` until `sync_post_sign_in` opens Shared Canvases.
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            app.session.worlds.account = Some(photocraft_engine::worlds::Account {
                endpoint: "https://komaphone.tedsoftware.org".into(),
                profile: photocraft_engine::scene::OwnerId::new(&"11".repeat(16)).unwrap(),
                device: photocraft_engine::scene::shared::DeviceId::new(&"22".repeat(16)).unwrap(),
            });
            #[cfg(not(target_arch = "wasm32"))]
            crate::komaphone_world::prune(&mut app, &ctx);
            #[cfg(target_arch = "wasm32")]
            crate::komaphone_world::sync_account_transition(&mut app);
            assert!(app.ui.world.pending_deep_link.is_some(), "prune None->Some must preserve pending_deep_link");

            crate::komaphone_account::sync_post_sign_in(&mut app);
            assert!(!app.ui.account.modal_open);
            assert!(app.ui.account.post_sign_in.is_none());
            assert!(!app.ui.komaphone.home_open, "sync_post_sign_in clears home_open");
            assert!(app.ui.world.open, "sync_post_sign_in opens Shared Canvases");

            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() }, |ui| {
                crate::komaphone_world::show(&mut app, ui);
            });
            out.textures_delta.clear();
            assert!(app.ui.world.pending_deep_link.is_none(), "Shared Canvases consumed pending_deep_link to preview invite");
            assert_eq!(app.ui.world.accept_code, "ABCD-EFGH");
        }
    }

    #[test]
    fn open_home_clears_stale_quick_join_error() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.komaphone.home_open = false;
        app.ui.komaphone.quick_join_error = Some("Paste an invite code or komaphone:// link to join.".into());
        assert!(open_home(&mut app));
        assert!(app.ui.komaphone.home_open);
        assert!(app.ui.komaphone.quick_join_error.is_none());
    }

    fn sample_room(phase: &str, members: &[(&str, &str)], waiting: &[(&str, &str)]) -> RoomView {
        let to_member = |(id, name): &(&str, &str)| {
            json!({
                "participant": {
                    "id": id.repeat(32),
                    "device": id.repeat(32),
                    "display_name": name
                },
                "connected": true,
                "ready": true
            })
        };
        serde_json::from_value(json!({
            "id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "revision": 3,
            "epoch": 1,
            "phase": phase,
            "round": 0,
            "mode": {"kind": "animation", "rotations": 2},
            "timer_ms": null,
            "moderator": "11111111111111111111111111111111",
            "members": members.iter().map(to_member).collect::<Vec<_>>(),
            "waiting": waiting.iter().map(to_member).collect::<Vec<_>>(),
            "paused": null,
            "deadline_ms": null,
            "assignment": null,
            "reveal": []
        }))
        .unwrap()
    }

    fn configure_signed_in(app: &mut PhotocraftApp, name: &str) {
        app.session.rooms.status = serde_json::from_value(json!({
            "hosted": true,
            "signed_in": true,
            "paired": true,
            "polling": true,
            "connected": true,
            "pending": 0,
            "endpoint": "https://komaphone.tedsoftware.org",
            "profile": {
                "id": "11111111111111111111111111111111",
                "device": "22222222222222222222222222222222",
                "display_name": name
            }
        }))
        .unwrap();
    }

    #[test]
    fn party_roster_summary_formats_self_first_archived_and_overflow() {
        let self_id = Some(ParticipantId::new(&"1".repeat(32)).unwrap());

        let solo = sample_room("lobby", &[("1", "Maya")], &[]);
        assert_eq!(party_roster_summary(&solo, self_id), ("In room · You".into(), "In room · You".into()));

        let trio = sample_room("lobby", &[("2", "Alex"), ("1", "Maya"), ("3", "Sam")], &[]);
        assert_eq!(party_roster_summary(&trio, self_id), ("In room · You, Alex, Sam".into(), "In room · You, Alex, Sam".into()));

        let archived = sample_room("archived", &[("1", "Maya"), ("2", "Alex")], &[]);
        assert_eq!(party_roster_summary(&archived, self_id), ("Archived room · You, Alex".into(), "Archived room · You, Alex".into()));

        let crowded = sample_room("lobby", &[("2", "Alex"), ("1", "Maya"), ("3", "Sam")], &[("4", "Pat"), ("5", "Riley")]);
        assert_eq!(party_roster_summary(&crowded, self_id), ("In room · You, Alex, Sam, +2 more".into(), "In room · You, Alex, Sam, Pat, Riley".into()));

        let no_actor = sample_room("drawing", &[("2", "Alex"), ("3", " ")], &[]);
        assert_eq!(party_roster_summary(&no_actor, None), ("In room · Alex".into(), "In room · Alex".into()));

        let empty = sample_room("archived", &[], &[]);
        assert_eq!(party_roster_summary(&empty, self_id), ("Archived room".into(), "Archived room".into()));
    }

    #[test]
    fn home_hides_quick_join_and_forgets_rects_when_in_room_including_archived() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        configure_signed_in(&mut app, "Maya");
        let ctx = egui::Context::default();
        let size = vec2(1280.0, 720.0);
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);

        // Initially not in a room: quick-join + Start visible; Open Party / Leave room absent.
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(control_rect(&ctx, "home.quickJoin.input").is_some());
        assert!(control_rect(&ctx, "home.quickJoin.submit").is_some());
        assert!(control_rect(&ctx, "home.party.start").is_some());
        assert!(control_rect(&ctx, "home.party.open").is_none());
        assert!(control_rect(&ctx, "home.party.leave").is_none());

        // Enter room across every phase (including archived): quick-join hidden & rects cleared.
        for phase in ["lobby", "drawing", "transfer", "reveal", "archived"] {
            app.ui.rooms.view_reveal = false;
            app.ui.komaphone.quick_join_error = Some("stale".into());
            ctx.data_mut(|d| d.insert_temp(quick_join_focus_key(), true));
            app.session.rooms.status.room = Some(sample_room(phase, &[("1", "Maya"), ("2", "Alex")], &[]));
            run_home_frame(&mut app, &ctx, size, vec![]);

            assert!(control_rect(&ctx, "home.quickJoin.input").is_none(), "quickJoin.input must hide in {phase}");
            assert!(control_rect(&ctx, "home.quickJoin.submit").is_none(), "quickJoin.submit must hide in {phase}");
            assert!(ctx.data(|d| d.get_temp::<bool>(quick_join_focus_key())).is_none(), "quickJoin focus cache cleared in {phase}");
            assert!(app.ui.komaphone.quick_join_error.is_none(), "quickJoin error cleared in {phase}");
            assert!(control_rect(&ctx, "home.party.start").is_none(), "home.party.start must hide in {phase}");
            assert!(control_rect(&ctx, "home.party.open").is_some(), "home.party.open must show in {phase}");
            assert_eq!(control_rect(&ctx, "home.room"), control_rect(&ctx, "home.party.open"));
            assert!(control_rect(&ctx, "home.party.leave").is_some(), "home.party.leave must show in {phase}");
        }

        // Clicking Open Party opens the Party lobby.
        click_control(&mut app, &ctx, size, "home.party.open");
        assert!(app.ui.rooms.open);

        // Return Home and leave room -> quick-join and Start return.
        assert!(open_home(&mut app));
        app.session.rooms.status.room = None;
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(control_rect(&ctx, "home.quickJoin.input").is_some());
        assert!(control_rect(&ctx, "home.quickJoin.submit").is_some());
        assert!(control_rect(&ctx, "home.party.start").is_some());
        assert!(control_rect(&ctx, "home.party.open").is_none());
        assert!(control_rect(&ctx, "home.party.leave").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn home_party_leave_dispatches_leave_command_for_lobby_and_archived() {
        for phase in ["lobby", "archived"] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = PhotocraftApp::new(Session::new(), Default::default());
            app.session.enable_rooms(dir.path().join("rooms.sqlite3"), Default::default()).unwrap();
            app.ui.komaphone.enabled = true;
            app.ui.rooms.view_reveal = false;
            configure_signed_in(&mut app, "Maya");
            app.session.rooms.status.room = Some(sample_room(phase, &[("1", "Maya"), ("2", "Alex")], &[]));

            let ctx = egui::Context::default();
            let size = vec2(1280.0, 720.0);
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            assert!(!app.session.rooms.busy());
            assert!(app.session.is_enabled("komaphone.room.leave"), "leave must be enabled in {phase}");
            click_control(&mut app, &ctx, size, "home.party.leave");
            assert!(app.session.rooms.busy(), "clicking Home Leave room must dispatch komaphone.room.leave in {phase}");
        }
    }

    #[test]
    fn home_in_room_long_names_align_cards_and_fit_all_themes() {
        let long_room =
            sample_room("lobby", &[("1", "Maya"), ("2", "AlexandriaTheExtraordinarilyLongDisplayName"), ("3", "BartholomewVonSketchingworth")], &[]);
        for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
            let mut app = PhotocraftApp::new(Session::new(), Default::default());
            app.ui.komaphone.enabled = true;
            app.custom_titlebar = true;
            configure_signed_in(&mut app, "Maya");
            app.session.rooms.status.room = Some(long_room.clone());
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            run_home_frame(&mut app, &ctx, size, vec![]);
            run_home_frame(&mut app, &ctx, size, vec![]);

            let vp = Rect::from_min_size(Pos2::ZERO, size);
            let open = control_rect(&ctx, "home.party.open").unwrap();
            let leave = control_rect(&ctx, "home.party.leave").unwrap();
            let worlds = control_rect(&ctx, "home.worlds").unwrap();
            assert!(vp.contains_rect(open) && vp.contains_rect(leave));
            assert!(open.right() + 8.0 <= leave.left(), "Open Party and Leave room must not overlap at {size:?}: {open:?} vs {leave:?}");
            assert!((open.top() - worlds.top()).abs() <= 2.0, "long roster must not push Party button row down: {open:?} vs {worlds:?}");
        }
        for kind in ThemeKind::ALL {
            let mut app = PhotocraftApp::new(Session::new(), Default::default());
            app.ui.komaphone.enabled = true;
            app.ui.theme = kind;
            configure_signed_in(&mut app, "Maya");
            app.session.rooms.status.room = Some(long_room.clone());
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            run_home_frame(&mut app, &ctx, vec2(1280.0, 720.0), vec![]);
            assert!(control_rect(&ctx, "home.party.open").is_some(), "theme {kind:?} missing Open Party");
            assert!(control_rect(&ctx, "home.party.leave").is_some(), "theme {kind:?} missing Leave room");
        }
    }

    #[test]
    fn home_in_room_renders_without_missing_glyphs_under_default_egui_fonts() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        configure_signed_in(&mut app, "Maya");
        app.session.rooms.status.room = Some(sample_room("lobby", &[("1", "Maya"), ("2", "Alex")], &[]));
        let ctx = egui::Context::default();
        let size = vec2(1280.0, 720.0);
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), ..Default::default() }, |ui| {
            crate::komaphone_home::top_bar(&mut app, ui);
            egui::CentralPanel::default().show(ui, |ui| crate::komaphone_home::show(&mut app, ui));
        });
        out.textures_delta.clear();
        assert!(control_rect(&ctx, "home.party.open").is_some());
        assert!(control_rect(&ctx, "home.party.leave").is_some());
    }

    #[test]
    fn home_removed_notice_renders_and_forgets_when_cleared() {
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        configure_signed_in(&mut app, "Alex");
        app.session.rooms.status.removed_notice = Some("You were removed by the host".into());
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let size = vec2(1280.0, 720.0);
        run_home_frame(&mut app, &ctx, size, vec![]);
        let dismiss = control_rect(&ctx, "home.removed.dismiss").expect("home removed dismiss rect");
        assert!(Rect::from_min_size(Pos2::ZERO, size).contains_rect(dismiss));
        app.session.rooms.status.removed_notice = None;
        run_home_frame(&mut app, &ctx, size, vec![]);
        assert!(control_rect(&ctx, "home.removed.dismiss").is_none());
    }
}
