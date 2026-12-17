//! Thin party view integration: in-round lifecycle sync, 44 px Party Banner,
//! collapsible 210 pt reference/note drawer, live Waiting Overlay, and round cue.
//! Textures are disposable and follow current grants; all mutations use the engine command seam.
use crate::komaphone_account::semantic_emerald;
use crate::komaphone_workspace::{editing_in_progress, forget_rect, forget_rects, local_save_label, open_workroom, remember};
use crate::{PhotocraftApp, theme::Tokens};
use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Order, Pos2, Rect, Response, RichText, Sense, Stroke, StrokeKind, TextFormat, TextureHandle,
    TextureId, Ui, Vec2, pos2, vec2,
};
use photocraft_engine::party::room::{PauseReason, Phase, Reference, RevealedEntry, RoomView};
use photocraft_engine::party::{AssetHash, Mode};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const BANNER_HEIGHT: f32 = 44.0;
const CONTROL_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const CONTROL_HEIGHT: f32 = 26.0;
const ROUND_CUE_DURATION_SECS: f64 = 1.8;
const ROUND_CUE_FADE_SECS: f64 = 0.4;
const MAX_PARTY_CHIPS: usize = 3;
const CORPSE_HEIGHT_PRESETS: [(u32, &str, &str); 3] =
    [(256, "256", "corpse.preset.256"), (512, "512", "corpse.preset.512"), (1024, "1024", "corpse.preset.1024")];

const BANNER_ONLY_CONTROL_IDS: &[&str] =
    &["party.backToRoom", "party.banner.onion", "party.refDrawer.toggle", "corpse.preset.256", "corpse.preset.512", "corpse.preset.1024"];

const CORPSE_PRESET_IDS: &[&str] = &["corpse.preset.256", "corpse.preset.512", "corpse.preset.1024"];

const DRAWER_CONTROL_IDS: &[&str] = &[
    "komaphone.animation.reference",
    "komaphone.animation.onionOpacity",
    "komaphone.animation.copyPrevious",
    "komaphone.room.note",
    "corpse.height.input",
    "corpse.height.apply",
    "corpse.height.reset",
    "corpse.height.confirmCrop",
    "corpse.height.fitArtwork",
    "corpse.height.cancelCrop",
];

const PARTY_CONTROL_IDS: &[&str] = &[
    "party.backToRoom",
    "party.banner.onion",
    "party.refDrawer.toggle",
    "party.refDrawer.close",
    "party.waiting.room",
    "corpse.preset.256",
    "corpse.preset.512",
    "corpse.preset.1024",
    "komaphone.animation.onion",
    "komaphone.room.submit",
    "komaphone.room.openDraft",
];

#[derive(Clone, Default)]
struct Textures(BTreeMap<AssetHash, TextureHandle>);

pub fn sync(app: &mut PhotocraftApp, ctx: &egui::Context) {
    app.session.rooms.media.reconcile(&app.session.rooms.status);
    let reveal_game = app.session.rooms.status.room.as_ref().and_then(|room| room.reveal.first()).map(|entry| match entry {
        RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment.id.game,
    });
    if reveal_game.is_none() {
        app.ui.rooms.announced_reveal = None;
        app.ui.rooms.restored_reveal = None;
        app.ui.rooms.requested_notes = None;
    } else if reveal_game != app.ui.rooms.announced_reveal {
        app.ui.rooms.announced_reveal = reveal_game;
        app.ui.rooms.view_reveal = true;
        if app.ui.komaphone.enabled {
            app.ui.rooms.open = false;
        }
    }
    let key = egui::Id::unique("komaphone-party-textures");
    let mut textures = ctx.data_mut(|data| data.remove_temp::<Textures>(key)).unwrap_or_default();
    textures.0.retain(|hash, _| app.session.rooms.media.images.contains_key(hash));
    for (hash, image) in &app.session.rooms.media.images {
        textures.0.entry(*hash).or_insert_with(|| {
            ctx.load_texture(
                format!("party-{}", hash.as_str()),
                egui::ColorImage::from_rgba_unmultiplied([image.width as usize, image.height as usize], &image.rgba),
                egui::TextureOptions::LINEAR,
            )
        });
    }
    ctx.data_mut(|data| data.insert_temp(key, textures));
}

pub(crate) fn texture(ctx: &egui::Context, hash: AssetHash) -> Option<(TextureId, Vec2)> {
    ctx.data(|data| data.get_temp::<Textures>(egui::Id::unique("komaphone-party-textures")))
        .and_then(|textures| textures.0.get(&hash).map(|texture| (texture.id(), texture.size_vec2())))
}

pub fn cached_hashes(ctx: &egui::Context) -> Vec<AssetHash> {
    ctx.data(|data| data.get_temp::<Textures>(egui::Id::unique("komaphone-party-textures")))
        .map(|textures| textures.0.keys().copied().collect())
        .unwrap_or_default()
}

fn run(app: &mut PhotocraftApp, id: &str, params: Value) {
    if let Err(error) = app.run(id, params) {
        app.ui.status = error;
    }
}

fn is_assigned(app: &PhotocraftApp) -> bool {
    app.session
        .rooms
        .status
        .room
        .as_ref()
        .and_then(|room| room.assignment.as_ref())
        .zip(app.session.active())
        .is_some_and(|(assignment, document)| app.session.local_projects.status(document.doc.id).project == Some(assignment.assignment.project))
}

/// True when the active document belongs to the current party assignment in `Drawing` or `Transfer`.
pub fn is_active_party_drawing(app: &PhotocraftApp) -> bool {
    is_assigned(app) && app.session.rooms.status.room.as_ref().is_some_and(|room| matches!(room.phase, Phase::Drawing | Phase::Transfer))
}

pub fn is_active_corpse_document(app: &PhotocraftApp, doc_id: photocraft_engine::doc::DocId) -> bool {
    app.session.rooms.status.room.as_ref().is_some_and(|room| {
        room.mode == Mode::ExquisiteCorpse
            && matches!(room.phase, Phase::Drawing | Phase::Transfer)
            && room.assignment.as_ref().is_some_and(|assignment| app.session.local_projects.status(doc_id).project == Some(assignment.assignment.project))
    })
}

/// Clear all tracked automation hit-rects owned by the in-round party UI when leaving party drawing.
pub fn forget_party_controls(ctx: &egui::Context) {
    forget_rects(ctx, PARTY_CONTROL_IDS.iter().chain(DRAWER_CONTROL_IDS.iter()).copied());
}

fn forget_drawer_controls(ctx: &egui::Context) {
    forget_rects(ctx, DRAWER_CONTROL_IDS.iter().copied());
    forget_rect(ctx, "party.refDrawer.close");
}

/// Advance in-round auto-open and honest `R1`/`L2` single-click submit lifecycles.
/// Intentionally separate from [`sync`] so pure media/reveal sync callers stay deterministic.
pub fn sync_round_lifecycle(app: &mut PhotocraftApp, now: f64) {
    let phase = app.session.rooms.status.room.as_ref().map(|room| room.phase);
    if phase != Some(Phase::Drawing) {
        app.ui.rooms.auto_opened_assignment = None;
        app.ui.rooms.pending_round_guard = None;
    } else {
        let pending = app
            .session
            .rooms
            .status
            .room
            .as_ref()
            .and_then(|room| room.assignment.as_ref().filter(|assignment| !assignment.submitted).map(|assignment| (room.round, assignment.assignment.id)));
        match pending {
            None => {
                app.ui.rooms.pending_round_guard = None;
            }
            Some((round, id)) => {
                if app.ui.rooms.pending_round_guard.is_some_and(|guarded| guarded != id) {
                    app.ui.rooms.pending_round_guard = None;
                }
                if is_assigned(app) {
                    app.ui.rooms.auto_opened_assignment = Some(id);
                    app.ui.rooms.pending_round_guard = None;
                } else if app.ui.rooms.auto_opened_assignment != Some(id) {
                    let unsafe_to_switch = app.ui.world.open
                        || app.ui.canvas.open
                        || app.ui.gallery.open
                        || !app.ui.komaphone.enabled
                        || app.ui.world.unfinished()
                        || app.ui.canvas.has_uncommitted_drawing()
                        || app.session.active().is_some_and(|doc| editing_in_progress(app) || !app.session.local_document_saved(doc.doc.id));
                    if unsafe_to_switch {
                        app.ui.rooms.pending_round_guard = Some(id);
                    } else if app.session.is_enabled("komaphone.room.openDraft") {
                        app.ui.rooms.auto_opened_assignment = Some(id);
                        app.ui.rooms.pending_round_guard = None;
                        match app.run("komaphone.room.openDraft", json!({})) {
                            Ok(_) => {
                                open_workroom(app);
                                app.ui.rooms.round_cue = Some((round, now));
                            }
                            Err(error) => {
                                app.ui.status = error;
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(expected) = app.ui.rooms.pending_submit {
        let still_valid = app.session.rooms.status.room.as_ref().is_some_and(|room| {
            matches!(room.phase, Phase::Drawing | Phase::Transfer)
                && room.assignment.as_ref().is_some_and(|assignment| assignment.assignment.id == expected && !assignment.submitted)
        });
        let local_error =
            app.session.local_projects.error.is_some() || app.session.active().is_some_and(|doc| app.session.local_projects.status(doc.doc.id).error.is_some());
        if !still_valid || local_error || app.session.rooms.status.error.is_some() || app.session.rooms.submission_error().is_some() {
            app.ui.rooms.pending_submit = None;
        } else if is_assigned(app) && !editing_in_progress(app) && app.session.is_enabled("komaphone.room.submit") {
            let note = app.session.rooms.status.room.as_ref().map(|room| submission_note(app, room)).unwrap_or_default();
            // Clear before dispatch so repeated frames can never issue a duplicate L2 submission.
            app.ui.rooms.pending_submit = None;
            run(app, "komaphone.room.submit", json!({"note": note}));
        }
    }
}

fn apply_corpse_height(app: &mut PhotocraftApp, action: crate::komaphone_corpse::CorpseHeightAction) {
    let crate::komaphone_corpse::CorpseHeightAction::Apply { height, allow_crop } = action;
    run(app, "komaphone.corpse.setSegmentHeight", json!({"height": height, "allowCrop": allow_crop}));
}

pub fn corpse_height_drag(app: &mut PhotocraftApp, ui: &Ui, response: &Response, xf: &crate::canvas::ViewXform) -> bool {
    if !is_assigned(app) {
        app.ui.rooms.corpse_view.cancel_height_drag();
        return false;
    }
    let Some(room) = app.session.rooms.status.room.as_ref() else {
        app.ui.rooms.corpse_view.cancel_height_drag();
        return false;
    };
    if room.mode != Mode::ExquisiteCorpse || !matches!(room.phase, Phase::Drawing | Phase::Transfer) {
        app.ui.rooms.corpse_view.cancel_height_drag();
        return false;
    }
    let enabled = app.session.is_enabled("komaphone.corpse.setSegmentHeight");
    let Some(doc) = app.session.active().map(|d| d.doc.clone()) else {
        app.ui.rooms.corpse_view.cancel_height_drag();
        return false;
    };
    let (consumed, action) = crate::komaphone_corpse::handle_height_drag(ui, response, xf, &doc, enabled, &mut app.ui.rooms.corpse_view);
    if let Some(action) = action {
        apply_corpse_height(app, action);
    }
    consumed
}

pub fn corpse_height_cursor(app: &PhotocraftApp, xf: &crate::canvas::ViewXform, hover: Option<Pos2>) -> Option<egui::CursorIcon> {
    if !is_assigned(app) {
        return None;
    }
    let room = app.session.rooms.status.room.as_ref()?;
    if room.mode != Mode::ExquisiteCorpse || !matches!(room.phase, Phase::Drawing | Phase::Transfer) {
        return None;
    }
    let height = app.session.active()?.doc.size.height;
    let enabled = app.session.is_enabled("komaphone.corpse.setSegmentHeight");
    crate::komaphone_corpse::height_handle_cursor(&app.ui.rooms.corpse_view, xf, height, hover, enabled)
}

pub fn submission_note(app: &PhotocraftApp, room: &RoomView) -> String {
    if !matches!(room.mode, Mode::Animation { .. }) {
        return String::new();
    }
    let Some(assignment) = &room.assignment else { return String::new() };
    if app.ui.rooms.note_assignment == Some(assignment.assignment.id)
        && app.ui.rooms.note_scope.as_ref().is_some_and(|(endpoint, id)| endpoint == &app.session.rooms.status.endpoint && *id == room.id)
    {
        return app.ui.rooms.note.clone();
    }
    app.session
        .rooms
        .status
        .note_draft
        .as_ref()
        .filter(|draft| draft.assignment == assignment.assignment.id)
        .map(|draft| draft.note.clone())
        .unwrap_or_default()
}

/// 44 px top Party Banner shown during an active party drawing round.
pub fn party_banner(app: &mut PhotocraftApp, ui: &mut Ui) {
    let now = ui.input(|input| input.time);
    sync_round_lifecycle(app, now);
    if !is_active_party_drawing(app) || app.ui.rooms.open || app.ui.gallery.open || has_reveal(app) {
        forget_rects(ui.ctx(), BANNER_ONLY_CONTROL_IDS.iter().copied());
        return;
    }
    let Some(room) = app.session.rooms.status.room.clone() else { return };
    let Some(assignment) = room.assignment.clone() else { return };

    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    let actor = app.session.rooms.status.profile.as_ref().map(|profile| profile.id);
    let timer_pill = deadline_or_pause_pill(&room);
    if timer_pill.as_ref().is_some_and(|pill| pill.repaint) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    }

    egui::Panel::top("komaphone-party-banner")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), BANNER_HEIGHT))
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(Margin::symmetric(8, 0)))
        .show(ui, |ui| {
            let full = ui.max_rect();
            crate::zoom_field::set_title_bar_rect(ui.ctx(), full);
            ui.painter().hline(full.x_range(), full.bottom() - 0.5, Stroke::new(1.0, tokens.separator));

            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 8.0 } else { full.right() };
            let usable_w = (right_edge - (full.left() + caption_left)).max(320.0);
            let compact = usable_w < 1240.0;
            let max_name_w = if usable_w >= 1380.0 {
                84.0
            } else if usable_w >= 1240.0 {
                62.0
            } else {
                40.0
            };

            // Left zone: Room back button, round badge, honest 2-3 player chips.
            let left_end = ui
                .horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = if compact { 4.0 } else { 5.0 };
                    ui.spacing_mut().button_padding = vec2(6.0, 3.0);
                    if caption_left > 0.0 {
                        ui.add_space(caption_left);
                    }
                    let back = room_back_button(ui, true).on_hover_text("Open Party Room");
                    remember(ui, "party.backToRoom", &back);
                    if back.clicked() {
                        app.ui.rooms.open = true;
                    }
                    paint_vline(ui, &tokens);
                    round_badge(ui, &tokens, &room);
                    for member in room.members.iter().take(MAX_PARTY_CHIPS) {
                        let is_you = Some(member.participant.id) == actor;
                        player_chip(ui, &tokens, &member.participant.display_name, is_you, member.connected, assignment.submitted, max_name_w);
                    }
                    ui.cursor().left()
                })
                .inner;

            // Right zone (placed right-to-left before OS caption buttons): Account Pill + Submit CTA + mode toggle.
            let right_rect = Rect::from_min_max(pos2(left_end.min(right_edge), full.top()), pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
            right_ui.spacing_mut().item_spacing.x = if compact { 4.0 } else { 6.0 };
            crate::komaphone_account::pill(app, &mut right_ui);
            submit_cta(app, &mut right_ui, &tokens, &room, &assignment, actor);
            crate::komaphone_studio::mode_toggle(app, &mut right_ui);
            let right_start = right_ui.cursor().right();

            // Center zone: mode-contextual quick controls + optional countdown/pause pill.
            let min_center_x = (left_end + 8.0).min(right_start);
            let max_center_x = (right_start - 8.0).max(min_center_x);
            let avail_center_w = max_center_x - min_center_x;
            let est_center_w = estimate_center_width(ui, &room, timer_pill.as_ref().map(|pill| pill.text.as_str()));
            let desired_left = (full.center().x - est_center_w * 0.5).clamp(min_center_x, (max_center_x - est_center_w).max(min_center_x));
            let center_rect = Rect::from_min_max(pos2(desired_left, full.top()), pos2((desired_left + avail_center_w).min(max_center_x), full.bottom()));
            let mut center_ui = ui.new_child(egui::UiBuilder::new().max_rect(center_rect).layout(Layout::left_to_right(Align::Center)));
            center_ui.shrink_clip_rect(center_rect);
            center_ui.spacing_mut().item_spacing.x = 4.0;
            center_ui.spacing_mut().button_padding = vec2(6.0, 3.0);
            banner_center_controls(app, &mut center_ui, &tokens, &room, assignment.submitted, timer_pill.as_ref());
            let actual_center_right = center_ui.cursor().left().min(max_center_x);

            // Draggable empty titlebar spacers (never overlapping interactive controls).
            let make_gap = |a: f32, b: f32| {
                let l = a + 4.0;
                let r = b - 4.0;
                (r > l + 4.0).then(|| Rect::from_min_max(pos2(l, full.top()), pos2(r, full.bottom())))
            };
            let gap_l = make_gap(left_end, desired_left);
            let gap_r = make_gap(actual_center_right, right_start);
            let modal_drag = match (gap_l, gap_r) {
                (Some(l), Some(r)) if l.width() >= r.width() => l,
                (Some(_), Some(r)) => r,
                (Some(l), None) => l,
                (None, Some(r)) => r,
                (None, None) => Rect::NOTHING,
            };
            ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), modal_drag));
            for (salt, rect) in [("komaphone-party-drag-l", gap_l), ("komaphone-party-drag-r", gap_r)] {
                if let Some(rect) = rect {
                    let response = ui.interact(rect, egui::Id::unique(salt), Sense::click_and_drag());
                    if response.drag_started() && app.custom_titlebar {
                        crate::titlebar::start_os_move(ui.ctx());
                    }
                    if response.double_clicked() && app.custom_titlebar {
                        let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                    }
                }
            }
            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
}

fn banner_center_controls(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens, room: &RoomView, submitted: bool, timer_pill: Option<&StatusPill>) {
    match room.mode {
        Mode::Animation { .. } => {
            forget_rects(ui.ctx(), CORPSE_PRESET_IDS.iter().copied());
            let has_prev = matches!(room.assignment.as_ref().and_then(|a| a.reference.as_ref()), Some(Reference::Animation { .. }));
            let onion_tip = if has_prev {
                "Toggle previous-frame onion skin overlay on the canvas"
            } else {
                "Toggle previous-frame onion skin overlay (shown once a previous frame exists)"
            };
            let onion = compact_toggle_button(ui, tokens, "Onion Skin", app.ui.rooms.animation.onion_skin, true, true).on_hover_text(onion_tip);
            remember(ui, "party.banner.onion", &onion);
            if !app.ui.rooms.ref_drawer_open {
                remember(ui, "komaphone.animation.onion", &onion);
            }
            if onion.clicked() {
                app.ui.rooms.animation.onion_skin = !app.ui.rooms.animation.onion_skin;
            }
            ui.add_space(2.0);
            let drawer = compact_toggle_button(ui, tokens, "Reference", app.ui.rooms.ref_drawer_open, true, false)
                .on_hover_text("Show or hide the previous-frame reference and handoff note drawer");
            remember(ui, "party.refDrawer.toggle", &drawer);
            if drawer.clicked() {
                app.ui.rooms.ref_drawer_open = !app.ui.rooms.ref_drawer_open;
            }
        }
        Mode::ExquisiteCorpse => {
            forget_rects(ui.ctx(), ["party.banner.onion", "komaphone.animation.onion"]);
            let current_height = app.session.active().map_or(photocraft_engine::rooms::corpse::BAND_HEIGHT, |d| d.doc.size.height);
            let disabled_reason = app.session.disabled_reason("komaphone.corpse.setSegmentHeight");
            let enabled = disabled_reason.is_none() && !submitted;
            let default_tip = "Set this segment's height (top seam stays anchored)";
            let mut chosen: Option<u32> = None;
            for (target, label, control_id) in CORPSE_HEIGHT_PRESETS {
                let selected = current_height == target;
                let tip = disabled_reason.as_deref().unwrap_or(default_tip);
                let resp =
                    compact_toggle_button(ui, tokens, label, selected, enabled, false).on_hover_text(format!("{tip}: {target} px")).on_disabled_hover_text(tip);
                remember(ui, control_id, &resp);
                if resp.clicked() && enabled && !selected {
                    chosen = Some(target);
                }
            }
            if let Some(target) = chosen {
                apply_corpse_preset(app, target);
            }
            ui.add_space(2.0);
            let drawer = compact_toggle_button(ui, tokens, "Part & Height", app.ui.rooms.ref_drawer_open, true, false)
                .on_hover_text("Show or hide the Exquisite Corpse part tracker and height controls");
            remember(ui, "party.refDrawer.toggle", &drawer);
            if drawer.clicked() {
                app.ui.rooms.ref_drawer_open = !app.ui.rooms.ref_drawer_open;
            }
        }
    }
    if let Some(pill) = timer_pill {
        ui.add_space(2.0);
        paint_status_pill(ui, tokens, pill);
    }
}

fn apply_corpse_preset(app: &mut PhotocraftApp, target: u32) {
    let Some(doc) = app.session.active().map(|d| d.doc.clone()) else { return };
    let current = doc.size.height;
    if target == current {
        return;
    }
    // Sync draft_height_sync before segment_height_controls runs so first-open does not wipe pending_crop_height.
    app.ui.rooms.corpse_view.draft_height = target;
    app.ui.rooms.corpse_view.draft_height_sync = Some((doc.id, current));
    app.ui.rooms.corpse_view.height_notice = None;
    if target < current && target < photocraft_engine::rooms::corpse::safe_min_height(&doc) {
        app.ui.rooms.corpse_view.pending_crop_height = Some(target);
        app.ui.rooms.ref_drawer_open = true;
    } else {
        app.ui.rooms.corpse_view.pending_crop_height = None;
        apply_corpse_height(app, crate::komaphone_corpse::CorpseHeightAction::Apply { height: target, allow_crop: false });
    }
}

fn submit_cta(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    tokens: &Tokens,
    room: &RoomView,
    assignment: &photocraft_engine::party::room::AssignmentView,
    actor: Option<photocraft_engine::party::ParticipantId>,
) {
    if assignment.submitted {
        forget_rect(ui.ctx(), "komaphone.room.submit");
        submitted_badge(ui, tokens);
        return;
    }
    let queued = app.ui.rooms.pending_submit.is_some() || app.session.rooms.submission_project() == Some(assignment.assignment.project);
    if queued {
        if app.ui.rooms.pending_submit.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(25));
        }
        let resp = ui
            .add_enabled(
                false,
                egui::Button::new(RichText::new("Saving & Submitting...").size(12.0).color(tokens.text_dim))
                    .fill(tokens.field)
                    .stroke(Stroke::new(1.0, tokens.field_border))
                    .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                    .min_size(vec2(0.0, CONTROL_HEIGHT)),
            )
            .on_disabled_hover_text("Waiting for durable local save before submitting");
        remember(ui, "komaphone.room.submit", &resp);
        return;
    }
    let editing = editing_in_progress(app);
    let can_submit_now = app.session.is_enabled("komaphone.room.submit");
    let can_queue_unsaved = app.session.rooms.available()
        && app.session.rooms.status.paired
        && room.members.iter().any(|member| Some(member.participant.id) == actor)
        && app.session.active().is_some_and(|doc| !app.session.local_document_saved(doc.doc.id));
    let enabled = !editing && !app.session.rooms.busy() && (can_submit_now || can_queue_unsaved);
    let tip = if can_submit_now {
        "Submit your drawing for this round (immutable once accepted)".to_owned()
    } else if can_queue_unsaved {
        "Saves locally, then submits your drawing for this round".to_owned()
    } else if editing {
        "Finish your current edit before submitting".to_owned()
    } else if app.session.rooms.busy() {
        "Wait for pending room work to finish".to_owned()
    } else {
        app.session.disabled_reason("komaphone.room.submit").unwrap_or_else(|| "Submission unavailable".into())
    };
    let resp = emerald_submit_button(ui, tokens, "Submit Drawing", enabled).on_hover_text(&tip).on_disabled_hover_text(&tip);
    remember(ui, "komaphone.room.submit", &resp);
    if resp.clicked() && enabled {
        if can_submit_now {
            let note = submission_note(app, room);
            run(app, "komaphone.room.submit", json!({"note": note}));
        } else {
            app.ui.rooms.pending_submit = Some(assignment.assignment.id);
        }
    }
}

/// Collapsible 210 pt reference/note drawer (or safe round-ready top guard bar when not assigned).
pub fn reference_panel(app: &mut PhotocraftApp, ui: &mut Ui) {
    // The Party Room owns the assignment/note controls while it is open. Avoid
    // duplicate controls behind it (and an automation rectangle for a covered button).
    if app.ui.rooms.open {
        return;
    }
    if !is_assigned(app) {
        forget_drawer_controls(ui.ctx());
        if let Some((round, assignment_id)) = app
            .session
            .rooms
            .status
            .room
            .as_ref()
            .filter(|room| room.phase == Phase::Drawing)
            .and_then(|room| room.assignment.as_ref().filter(|assignment| !assignment.submitted).map(|assignment| (room.round, assignment.assignment.id)))
        {
            let tokens = Tokens::get(ui.ctx());
            let round_num = u16::from(round) + 1;
            let now = ui.input(|input| input.time);
            egui::Panel::top("komaphone-next-assignment").frame(egui::Frame::NONE.fill(tokens.card).inner_margin(Margin::symmetric(12, 6))).show(ui, |ui| {
                let full = ui.max_rect();
                ui.painter().hline(full.x_range(), full.bottom() - 0.5, Stroke::new(1.0, tokens.accent_border));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (dot_rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                    ui.painter().circle_filled(dot_rect.center(), 3.5, tokens.accent);
                    ui.label(RichText::new(format!("Round {round_num} is ready")).strong().color(tokens.text));
                    ui.label(RichText::new("Your open work stays safe.").color(tokens.text_dim));
                    let enabled = app.session.is_enabled("komaphone.room.openDraft");
                    let open_btn = ui.add_enabled(enabled, matte_primary_button(&tokens, &format!("Open Round {round_num}")));
                    remember(ui, "komaphone.room.openDraft", &open_btn);
                    if open_btn.clicked() {
                        match app.run("komaphone.room.openDraft", json!({})) {
                            Ok(_) => {
                                app.ui.rooms.auto_opened_assignment = Some(assignment_id);
                                app.ui.rooms.pending_round_guard = None;
                                open_workroom(app);
                                app.ui.rooms.round_cue = Some((round, now));
                            }
                            Err(error) => {
                                app.ui.status = error;
                            }
                        }
                    }
                });
            });
        }
        return;
    }
    let Some(room) = app.session.rooms.status.room.clone() else {
        forget_drawer_controls(ui.ctx());
        return;
    };
    if !matches!(room.phase, Phase::Drawing | Phase::Transfer) {
        forget_drawer_controls(ui.ctx());
        return;
    }
    // Always surface pending crop confirmation or submission errors.
    if app.ui.rooms.corpse_view.pending_crop_height.is_some() || app.session.rooms.submission_error().is_some() {
        app.ui.rooms.ref_drawer_open = true;
    }
    if !app.ui.rooms.ref_drawer_open {
        forget_drawer_controls(ui.ctx());
        return;
    }

    let tokens = Tokens::get(ui.ctx());
    let title = match room.mode {
        Mode::Animation { .. } => "Reference",
        Mode::ExquisiteCorpse => "Part & Height",
    };
    let submitted = room.assignment.as_ref().is_some_and(|assignment| assignment.submitted);
    egui::Panel::left("komaphone-reference-panel")
        .resizable(true)
        .default_size(210.0)
        .size_range(190.0..=280.0)
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(Margin::same(8)))
        .show(ui, |ui| {
            let outer = ui.max_rect();
            ui.painter().vline(outer.right() - 0.5, outer.y_range(), Stroke::new(1.0, tokens.separator));
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).strong().color(tokens.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let close = ui
                        .add(matte_secondary_button(&tokens, "Hide").min_size(vec2(0.0, 22.0)))
                        .on_hover_text("Collapse the reference drawer for more canvas space");
                    remember(ui, "party.refDrawer.close", &close);
                    if close.clicked() {
                        app.ui.rooms.ref_drawer_open = false;
                    }
                });
            });
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(4.0);
            egui::ScrollArea::vertical().id_salt("komaphone-reference-scroll").show(ui, |ui| {
                if let Some(actor) = app.session.rooms.status.profile.as_ref().map(|profile| profile.id) {
                    match room.mode {
                        Mode::Animation { .. } => {
                            let previous = match room.assignment.as_ref().and_then(|assignment| assignment.reference.as_ref()) {
                                Some(Reference::Animation { image, .. }) => texture(ui.ctx(), image.hash),
                                _ => None,
                            };
                            let enabled = app.session.is_enabled("komaphone.animation.copyPrevious");
                            if crate::komaphone_animation::reference(ui, &mut app.ui.rooms.animation, &room, actor, previous, enabled) {
                                run(app, "komaphone.animation.copyPrevious", json!({}));
                            }
                        }
                        Mode::ExquisiteCorpse => {
                            corpse_part_tracker(ui, &tokens, room.round, submitted);
                            ui.add_space(4.0);
                            let current_height = app.session.active().map_or(photocraft_engine::rooms::corpse::BAND_HEIGHT, |d| d.doc.size.height);
                            crate::komaphone_corpse::seam_caption(
                                ui,
                                room.round,
                                matches!(room.assignment.as_ref().and_then(|assignment| assignment.reference.as_ref()), Some(Reference::Missing)),
                                current_height,
                            );
                            if let Some(doc) = app.session.active().map(|d| d.doc.clone()) {
                                let disabled_reason = app.session.disabled_reason("komaphone.corpse.setSegmentHeight");
                                let enabled = disabled_reason.is_none();
                                if let Some(action) = crate::komaphone_corpse::segment_height_controls(
                                    ui,
                                    &mut app.ui.rooms.corpse_view,
                                    &doc,
                                    enabled,
                                    disabled_reason.as_deref(),
                                ) {
                                    apply_corpse_height(app, action);
                                }
                            }
                        }
                    }
                }
                note_editor(app, ui, &room);
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                ui.label(RichText::new(local_save_label(app)).small().color(tokens.text_dim));
                reference_errors(app, ui, &tokens);
            });
        });
}

fn corpse_part_tracker(ui: &mut Ui, tokens: &Tokens, round: u8, submitted: bool) {
    let emerald = semantic_emerald(tokens);
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (index, label) in [(0u8, "Head"), (1u8, "Torso"), (2u8, "Legs")] {
                let done = index < round || (index == round && submitted);
                let current = index == round && !submitted;
                ui.horizontal(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                    let painter = ui.painter();
                    if done {
                        painter.circle_filled(icon_rect.center(), 4.5, emerald);
                    } else if current {
                        painter.circle_filled(icon_rect.center(), 4.5, tokens.accent);
                    } else {
                        painter.circle_stroke(icon_rect.center(), 4.0, Stroke::new(1.2, tokens.field_border));
                    }
                    let text = if current { RichText::new(label).strong().color(tokens.text) } else { RichText::new(label).color(tokens.text_dim) };
                    ui.label(text);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let status = if done {
                            "Done"
                        } else if current {
                            "Current"
                        } else {
                            "Upcoming"
                        };
                        ui.label(RichText::new(status).small().color(tokens.text_dim));
                    });
                });
            }
        });
}

fn reference_errors(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let media_error = app.session.rooms.media.error.clone();
    let status_error = app.session.rooms.status.error.clone();
    let submission_error = app.session.rooms.submission_error().map(str::to_owned);
    if media_error.is_some() || status_error.is_some() || submission_error.is_some() {
        ui.add_space(6.0);
        egui::Frame::NONE
            .fill(tokens.card)
            .stroke(Stroke::new(1.0, tokens.danger))
            .corner_radius(CornerRadius::same(CONTROL_RADIUS))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                if let Some(error) = media_error.as_deref() {
                    ui.colored_label(tokens.text, error);
                }
                if let Some(error) = status_error.as_deref() {
                    ui.colored_label(tokens.text, error);
                }
                if let Some(sub_error) = submission_error.as_deref() {
                    if status_error.as_deref() != Some(sub_error) {
                        ui.colored_label(tokens.text, sub_error);
                    }
                    matte_cmd_button(app, ui, tokens, "Dismiss", "komaphone.room.dismissError", json!({}));
                }
            });
    }
    if !app.session.rooms.status.connected {
        ui.add_space(4.0);
        ui.label(RichText::new("Service unavailable · your drawing stays saved locally").small().color(tokens.text_dim));
    }
}

/// Live centered Waiting Overlay shown below the 44 px Party Banner after the local player submits.
pub fn waiting_overlay(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let show = is_active_party_drawing(app)
        && !app.ui.rooms.open
        && !app.ui.gallery.open
        && !has_reveal(app)
        && app.session.rooms.status.room.as_ref().and_then(|room| room.assignment.as_ref()).is_some_and(|assignment| assignment.submitted);
    if !show {
        forget_rect(ctx, "party.waiting.room");
        return;
    }
    let Some(room) = app.session.rooms.status.room.clone() else {
        forget_rect(ctx, "party.waiting.room");
        return;
    };

    let tokens = Tokens::get(ctx);
    let emerald = semantic_emerald(&tokens);
    let actor = app.session.rooms.status.profile.as_ref().map(|profile| profile.id);
    let moderator = actor == Some(room.moderator);
    let banner_h = crate::titlebar::bar_height(app, ctx, BANNER_HEIGHT);
    let content = ctx.content_rect();
    let safe_bounds = Rect::from_min_max(pos2(content.left(), (content.top() + banner_h + 8.0).min(content.bottom())), content.max);

    let card_frame = egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::same(18))
        .shadow(egui::Shadow { offset: [0, 8], blur: 20, spread: 0, color: tokens.shadow });

    egui::Area::new(egui::Id::unique("komaphone-waiting-overlay"))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, banner_h * 0.5))
        .constrain_to(safe_bounds)
        .movable(false)
        .show(ctx, |ui| {
            card_frame.show(ui, |ui| {
                ui.set_min_width(300.0);
                ui.set_max_width(420.0);
                ui.horizontal(|ui| {
                    let (badge_rect, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                    ui.painter().circle_filled(badge_rect.center(), 9.0, emerald_cta_fill(&tokens, false, false));
                    paint_checkmark(ui.painter(), badge_rect.center(), 4.2, Color32::WHITE);
                    ui.label(RichText::new("Submitted! Waiting for friends...").size(16.0).strong().color(tokens.text));
                });
                ui.add_space(4.0);
                ui.label(RichText::new("Your drawing is locked in for this round. Waiting for the next phase.").color(tokens.text_dim));

                ui.add_space(12.0);
                egui::Frame::NONE
                    .fill(tokens.field)
                    .stroke(Stroke::new(1.0, tokens.field_border))
                    .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width().max(1.0));
                        ui.spacing_mut().item_spacing.y = 6.0;
                        for member in &room.members {
                            let is_you = Some(member.participant.id) == actor;
                            ui.horizontal(|ui| {
                                let (dot_rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                                if is_you {
                                    ui.painter().circle_filled(dot_rect.center(), 4.0, emerald);
                                    ui.label(RichText::new("You · Submitted").strong().color(tokens.text));
                                    if !member.connected {
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.label(RichText::new("Offline").small().color(tokens.text_dim));
                                        });
                                    }
                                } else {
                                    // MemberView only exposes connected/ready — never fabricate peer submitted flags.
                                    let dot_color = if member.connected { emerald } else { tokens.warning };
                                    ui.painter().circle_filled(dot_rect.center(), 4.0, dot_color);
                                    ui.add(egui::Label::new(RichText::new(&member.participant.display_name).color(tokens.text)).truncate());
                                    if member.participant.id == room.moderator {
                                        ui.label(RichText::new("Host").small().color(tokens.text_dim));
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let status = if member.connected { "Online" } else { "Disconnected" };
                                        ui.label(RichText::new(status).small().color(tokens.text_dim));
                                    });
                                }
                            });
                        }
                    });

                if let Some(reason) = room.paused {
                    ui.add_space(10.0);
                    egui::Frame::NONE
                        .fill(tokens.field)
                        .stroke(Stroke::new(1.0, tokens.warning))
                        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width().max(1.0));
                            ui.horizontal(|ui| {
                                let (dot_rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                                ui.painter().circle_filled(dot_rect.center(), 3.5, tokens.warning);
                                ui.label(RichText::new(pause_reason_text(reason)).color(tokens.text));
                            });
                        });
                }

                if moderator {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                        if room.paused.is_some() {
                            matte_cmd_button(app, ui, &tokens, "Resume", "komaphone.room.resume", json!({}));
                        } else {
                            matte_cmd_button(app, ui, &tokens, "Pause", "komaphone.room.pause", json!({}));
                        }
                        matte_cmd_button(app, ui, &tokens, "End and keep incomplete game", "komaphone.room.end", json!({"reason": "Host ended the game"}));
                    });
                    for member in room.members.iter().filter(|member| !member.connected) {
                        ui.add_space(4.0);
                        matte_cmd_button(
                            app,
                            ui,
                            &tokens,
                            &format!("Skip {} with placeholder", member.participant.display_name),
                            "komaphone.room.skip",
                            json!({"participant": member.participant.id, "reason": "Host skipped disconnected participant"}),
                        );
                    }
                }

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let room_btn = ui.add(matte_secondary_button(&tokens, "Open Party Room"));
                    remember(ui, "party.waiting.room", &room_btn);
                    if room_btn.clicked() {
                        app.ui.rooms.open = true;
                    }
                });
            });
        });
}

/// Subtle non-interactive matte pill announcing a newly opened round for 1.8 seconds.
pub fn round_cue_overlay(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let Some((round, started)) = app.ui.rooms.round_cue else { return };
    let elapsed = ctx.input(|input| input.time) - started;
    if !elapsed.is_finite() || !(0.0..ROUND_CUE_DURATION_SECS).contains(&elapsed) {
        app.ui.rooms.round_cue = None;
        return;
    }
    let tokens = Tokens::get(ctx);
    let fade_start = ROUND_CUE_DURATION_SECS - ROUND_CUE_FADE_SECS;
    let alpha = if elapsed > fade_start { ((ROUND_CUE_DURATION_SECS - elapsed) / ROUND_CUE_FADE_SECS) as f32 } else { 1.0 }.clamp(0.0, 1.0);
    let top_offset = 68.0_f32.max(crate::titlebar::bar_height(app, ctx, BANNER_HEIGHT) + 16.0);
    egui::Area::new(egui::Id::unique("komaphone-round-cue"))
        .order(Order::Tooltip)
        .interactable(false)
        .movable(false)
        .anchor(Align2::CENTER_TOP, vec2(0.0, top_offset))
        .show(ctx, |ui| {
            ui.set_opacity(alpha);
            egui::Frame::NONE
                .fill(tokens.card)
                .stroke(Stroke::new(1.0, tokens.accent_border))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .inner_margin(Margin::symmetric(14, 7))
                .shadow(egui::Shadow { offset: [0, 4], blur: 12, spread: 0, color: tokens.shadow })
                .show(ui, |ui| {
                    ui.label(RichText::new(format!("Round {} - Draw!", u16::from(round) + 1)).size(14.0).strong().color(tokens.text));
                });
        });
    ctx.request_repaint();
}

pub fn note_editor(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView) {
    if !matches!(room.mode, Mode::Animation { .. }) {
        return;
    }
    let Some(assignment) = room.assignment.as_ref() else { return };
    let scope = (app.session.rooms.status.endpoint.clone(), room.id);
    if app.ui.rooms.note_assignment != Some(assignment.assignment.id) || app.ui.rooms.note_scope.as_ref() != Some(&scope) {
        app.ui.rooms.note_assignment = Some(assignment.assignment.id);
        app.ui.rooms.note_scope = Some(scope);
        app.ui.rooms.note = app
            .session
            .rooms
            .status
            .note_draft
            .as_ref()
            .filter(|note| note.assignment == assignment.assignment.id)
            .map(|note| note.note.clone())
            .unwrap_or_default();
        app.ui.rooms.note_ack = app.ui.rooms.note.clone();
    }
    if let Some(saved) = app.session.rooms.status.note_draft.as_ref().filter(|draft| draft.assignment == assignment.assignment.id)
        && saved.note != app.ui.rooms.note_ack
    {
        if app.ui.rooms.note == app.ui.rooms.note_ack {
            app.ui.rooms.note = saved.note.clone();
        }
        app.ui.rooms.note_ack = saved.note.clone();
    }
    ui.separator();
    ui.label("Note for the next artist (optional)");
    let enabled = room.phase == Phase::Drawing && !assignment.submitted;
    let response = ui.add_enabled(enabled, egui::TextEdit::multiline(&mut app.ui.rooms.note).desired_rows(2).char_limit(256));
    remember(ui, "komaphone.room.note", &response);
    let saved =
        app.session.rooms.status.note_draft.as_ref().is_some_and(|draft| draft.assignment == assignment.assignment.id && draft.note == app.ui.rooms.note);
    if enabled && !saved && !app.session.rooms.busy() {
        run(app, "komaphone.room.setNote", json!({"note": app.ui.rooms.note}));
    }
    ui.weak(if saved { "Note saved locally · excluded from artwork" } else { "Saving note locally…" });
}

pub fn overlay(app: &PhotocraftApp, painter: &egui::Painter, xf: &crate::canvas::ViewXform, hover_pos: Option<Pos2>) {
    if !is_assigned(app) {
        forget_rect(painter.ctx(), "corpse.height.handle");
        return;
    }
    let Some(room) = app.session.rooms.status.room.as_ref() else {
        forget_rect(painter.ctx(), "corpse.height.handle");
        return;
    };
    if !matches!(room.phase, Phase::Drawing | Phase::Transfer) {
        forget_rect(painter.ctx(), "corpse.height.handle");
        return;
    }
    match room.assignment.as_ref().and_then(|a| a.reference.as_ref()) {
        Some(Reference::Animation { image, .. }) => {
            if let Some((texture, _)) = texture(painter.ctx(), image.hash) {
                crate::komaphone_animation::onion_overlay(painter, &app.ui.rooms.animation, xf, texture)
            }
        }
        Some(Reference::Seam { image, .. }) => {
            if let Some((texture, _)) = texture(painter.ctx(), image.hash) {
                crate::komaphone_corpse::seam_overlay(painter, xf, texture)
            }
        }
        _ => {}
    }
    if room.mode == Mode::ExquisiteCorpse
        && let Some(doc) = app.session.active()
    {
        let enabled = app.session.is_enabled("komaphone.corpse.setSegmentHeight");
        crate::komaphone_corpse::height_handle_overlay(painter.ctx(), painter, xf, doc.doc.size.height, enabled, &app.ui.rooms.corpse_view, hover_pos);
    } else {
        forget_rect(painter.ctx(), "corpse.height.handle");
    }
}

pub fn has_reveal(app: &PhotocraftApp) -> bool {
    app.ui.rooms.view_reveal
        && app.session.rooms.status.room.as_ref().is_some_and(|room| !room.reveal.is_empty() && matches!(room.phase, Phase::Reveal | Phase::Archived))
}

pub fn reveal(app: &mut PhotocraftApp, ui: &mut Ui) {
    crate::komaphone_reveal::show(app, ui);
}

// ------------------------------------------------------------------ Formatting & styling helpers

struct StatusPill {
    text: String,
    urgent: bool,
    repaint: bool,
    tooltip: &'static str,
}

fn short_part_name(round: u8) -> &'static str {
    match round {
        0 => "Head",
        1 => "Torso",
        2 => "Legs",
        _ => "Part",
    }
}

fn round_badge_text(room: &RoomView) -> String {
    let current = u16::from(room.round) + 1;
    match room.mode {
        Mode::Animation { rotations } => {
            let total = room
                .mode
                .rounds(room.members.len())
                .map(u16::from)
                .unwrap_or_else(|_| u16::from(rotations).saturating_mul(u16::try_from(room.members.len().max(1)).unwrap_or(1)));
            format!("Animation · Rd {current}/{total}")
        }
        Mode::ExquisiteCorpse => format!("Corpse · Rd {current}: {}", short_part_name(room.round)),
    }
}

fn pause_reason_text(reason: PauseReason) -> &'static str {
    match reason {
        PauseReason::Moderator => "Paused by the host",
        PauseReason::Disconnected => "Waiting for a disconnected player",
        PauseReason::Restart => "Service restarted — waiting for the host to resume",
    }
}

fn current_unix_ms() -> Option<u64> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        u64::try_from(chrono::Utc::now().timestamp_millis()).ok()
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
}

fn format_deadline_label(deadline_ms: u64, now_ms: Option<u64>) -> (String, bool, bool) {
    let Some(now_ms) = now_ms else {
        return ("Timed".into(), false, false);
    };
    let remaining_ms = deadline_ms.saturating_sub(now_ms);
    let secs = remaining_ms.div_ceil(1000);
    let mins = secs / 60;
    let rem = secs % 60;
    let text = if mins > 99 { format!("{mins}:{rem:02}") } else { format!("{mins:02}:{rem:02}") };
    (text, secs <= 30, remaining_ms > 0)
}

fn deadline_or_pause_pill(room: &RoomView) -> Option<StatusPill> {
    if let Some(deadline_ms) = room.deadline_ms {
        let now_ms = current_unix_ms();
        let (text, urgent, repaint) = format_deadline_label(deadline_ms, now_ms);
        let tooltip = if now_ms.is_some() { "Time remaining in this round" } else { "Timed round" };
        Some(StatusPill { text, urgent, repaint, tooltip })
    } else {
        room.paused.map(|reason| StatusPill { text: "Paused".into(), urgent: true, repaint: false, tooltip: pause_reason_text(reason) })
    }
}

fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |x: u8, y: u8| -> u8 { (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round().clamp(0.0, 255.0) as u8 };
    Color32::from_rgb(blend(a.r(), b.r()), blend(a.g(), b.g()), blend(a.b(), b.b()))
}

/// Calm matte emerald CTA fill preserving >= 4.5:1 WCAG contrast with white text on all themes.
fn emerald_cta_fill(tokens: &Tokens, hovered: bool, pressed: bool) -> Color32 {
    let base = if tokens.kind.is_dark() { Color32::from_rgb(0x1D, 0x7A, 0x4A) } else { semantic_emerald(tokens) };
    if pressed {
        mix_color(base, Color32::BLACK, 0.22)
    } else if hovered {
        mix_color(base, Color32::BLACK, 0.10)
    } else {
        base
    }
}

fn matte_primary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).strong().size(12.0).color(tokens.primary_text))
        .fill(tokens.primary_bg)
        .stroke(Stroke::new(1.0, tokens.accent_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .min_size(vec2(0.0, CONTROL_HEIGHT))
}

fn matte_secondary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).size(12.0).color(tokens.text))
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.field_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .min_size(vec2(0.0, CONTROL_HEIGHT))
}

fn matte_cmd_button(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens, label: &str, id: &str, params: Value) {
    let response = ui.add_enabled(app.session.is_enabled(id), matte_secondary_button(tokens, label));
    remember(ui, id, &response);
    if response.clicked() {
        run(app, id, params);
    }
}

/// Crisp matte `"Room"` back button mirroring `komaphone_workspace::home_back_button` with a
/// painted vector left arrow (no `U+2190` glyph, so default test fonts never fail).
fn room_back_button(ui: &mut Ui, enabled: bool) -> Response {
    let tokens = Tokens::get(ui.ctx());
    let pad = vec2(7.0, 3.0);
    let arrow_w = 10.0;
    let gap = 4.0;
    let galley = ui.painter().layout_no_wrap("Room".into(), FontId::proportional(12.0), if enabled { tokens.text } else { tokens.text_dim });
    let size = vec2(pad.x * 2.0 + arrow_w + gap + galley.size().x, (pad.y * 2.0 + galley.size().y).max(CONTROL_HEIGHT));
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            tokens.field
        } else if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if resp.has_focus() { tokens.accent_border } else { tokens.field_border };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let ink = if enabled { tokens.text } else { tokens.text_dim };
        let cy = rect.center().y;
        let x0 = rect.left() + pad.x + 1.5;
        let x1 = x0 + arrow_w - 2.0;
        let stroke = Stroke::new(1.3, ink);
        ui.painter().line_segment([pos2(x1, cy), pos2(x0, cy)], stroke);
        ui.painter().line(vec![pos2(x0 + 3.2, cy - 3.2), pos2(x0, cy), pos2(x0 + 3.2, cy + 3.2)], stroke);
        let text_pos = pos2(rect.left() + pad.x + arrow_w + gap, cy - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, ink);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Room"));
    resp
}

fn paint_vline(ui: &mut Ui, tokens: &Tokens) {
    let (rect, _) = ui.allocate_exact_size(vec2(1.0, 18.0), Sense::hover());
    ui.painter().vline(rect.center().x, rect.y_range(), Stroke::new(1.0, tokens.separator));
}

fn paint_checkmark(painter: &egui::Painter, center: Pos2, scale: f32, color: Color32) {
    let points = vec![
        pos2(center.x - scale * 0.85, center.y + scale * 0.05),
        pos2(center.x - scale * 0.2, center.y + scale * 0.7),
        pos2(center.x + scale * 0.9, center.y - scale * 0.65),
    ];
    painter.line(points, Stroke::new(1.6, color));
}

fn round_badge(ui: &mut Ui, tokens: &Tokens, room: &RoomView) {
    let text = round_badge_text(room);
    let galley = ui.painter().layout_no_wrap(text, FontId::proportional(12.0), tokens.text);
    let pad_x = 8.0;
    let size = vec2(galley.size().x + pad_x * 2.0, 24.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.card, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        let text_pos = pos2(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, tokens.text);
    }
}

fn player_chip(ui: &mut Ui, tokens: &Tokens, display_name: &str, is_you: bool, connected: bool, local_submitted: bool, max_name_w: f32) {
    let emerald = semantic_emerald(tokens);
    let label = if is_you { "You" } else { display_name };
    let mut job = egui::text::LayoutJob::single_section(label.to_owned(), TextFormat::simple(FontId::proportional(11.5), tokens.text));
    job.wrap = egui::text::TextWrapping::truncate_at_width(if is_you { 48.0 } else { max_name_w });
    let galley = ui.painter().layout_job(job);
    let pad_x = 6.0;
    let dot_d = 6.0;
    let gap = 4.0;
    let width = pad_x + dot_d + gap + galley.size().x + pad_x;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
    let dot_color = if is_you {
        if connected || local_submitted { emerald } else { tokens.warning }
    } else if connected {
        emerald
    } else {
        tokens.warning
    };
    if ui.is_rect_visible(rect) {
        let border = if is_you && local_submitted { emerald } else { tokens.card_border };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().circle_filled(pos2(rect.left() + pad_x + dot_d * 0.5, rect.center().y), 3.0, dot_color);
        let text_pos = pos2(rect.left() + pad_x + dot_d + gap, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, tokens.text);
    }
    let tooltip = if is_you {
        let state = if local_submitted { "Submitted" } else { "Drawing" };
        if connected { format!("You · {state}") } else { format!("You · {state} · Offline") }
    } else {
        let state = if connected { "Online" } else { "Offline" };
        format!("{display_name} · {state}")
    };
    resp.on_hover_text(tooltip);
}

fn compact_toggle_button(ui: &mut Ui, tokens: &Tokens, label: &str, active: bool, enabled: bool, show_dot: bool) -> Response {
    let pad_x = 7.0;
    let dot_extra = if show_dot { 10.0 } else { 0.0 };
    let text_color = if !enabled { tokens.text_dim } else { tokens.text };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(11.5), text_color);
    let size = vec2(pad_x * 2.0 + dot_extra + galley.size().x, CONTROL_HEIGHT);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let fill = if !enabled {
            tokens.field
        } else if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if active {
            tokens.accent_soft
        } else if resp.hovered() {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if (active && enabled) || resp.has_focus() { tokens.accent_border } else { tokens.field_border };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let mut cursor_x = rect.left() + pad_x;
        if show_dot {
            let dot_c = pos2(cursor_x + 3.0, rect.center().y);
            if active {
                ui.painter().circle_filled(dot_c, 3.0, tokens.accent);
            } else {
                ui.painter().circle_stroke(dot_c, 2.8, Stroke::new(1.1, tokens.text_dim));
            }
            cursor_x += dot_extra;
        }
        let text_pos = pos2(cursor_x, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, text_color);
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, active, label));
    resp
}

fn paint_status_pill(ui: &mut Ui, tokens: &Tokens, pill: &StatusPill) {
    let font = FontId::monospace(11.5);
    let galley = ui.painter().layout_no_wrap(pill.text.clone(), font, tokens.text);
    let pad_x = 7.0;
    let dot_extra = if pill.urgent { 9.0 } else { 0.0 };
    let size = vec2(pad_x * 2.0 + dot_extra + galley.size().x, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let border = if pill.urgent { tokens.warning } else { tokens.card_border };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.card, Stroke::new(1.0, border), StrokeKind::Inside);
        let mut x = rect.left() + pad_x;
        if pill.urgent {
            ui.painter().circle_filled(pos2(x + 2.5, rect.center().y), 2.5, tokens.warning);
            x += dot_extra;
        }
        ui.painter().galley(pos2(x, rect.center().y - galley.size().y * 0.5), galley, tokens.text);
    }
    resp.on_hover_text(pill.tooltip);
}

fn estimate_center_width(ui: &Ui, room: &RoomView, timer_text: Option<&str>) -> f32 {
    let measure = |label: &str, font: FontId, extra: f32| ui.painter().layout_no_wrap(label.to_owned(), font, Color32::WHITE).size().x + extra;
    let prop = FontId::proportional(11.5);
    let mut width = match room.mode {
        Mode::Animation { .. } => measure("Onion Skin", prop.clone(), 24.0) + 6.0 + measure("Reference", prop, 14.0),
        Mode::ExquisiteCorpse => {
            let presets: f32 = CORPSE_HEIGHT_PRESETS.iter().map(|(_, label, _)| measure(label, prop.clone(), 14.0)).sum();
            presets + 8.0 + 6.0 + measure("Part & Height", prop, 14.0)
        }
    };
    if let Some(text) = timer_text {
        width += 6.0 + measure(text, FontId::monospace(11.5), 23.0);
    }
    width
}

fn emerald_submit_button(ui: &mut Ui, tokens: &Tokens, label: &str, enabled: bool) -> Response {
    let pad_x = 10.0;
    let check_w = 10.0;
    let gap = 5.0;
    let ink = if enabled { Color32::WHITE } else { tokens.text_dim };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(12.0), ink);
    let size = vec2(pad_x * 2.0 + check_w + gap + galley.size().x, CONTROL_HEIGHT);
    let (rect, resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let (fill, border) = if enabled {
            let hovered = resp.hovered();
            let pressed = resp.is_pointer_button_down_on();
            let border = if tokens.kind.is_dark() { semantic_emerald(tokens) } else { mix_color(semantic_emerald(tokens), Color32::BLACK, 0.18) };
            (emerald_cta_fill(tokens, hovered, pressed), border)
        } else {
            (tokens.field, tokens.field_border)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        if resp.has_focus() {
            ui.painter().rect_stroke(rect.expand(1.5), CornerRadius::same(5), Stroke::new(1.5, tokens.accent), StrokeKind::Outside);
        }
        let check_center = pos2(rect.left() + pad_x + check_w * 0.5, rect.center().y);
        paint_checkmark(ui.painter(), check_center, 4.0, ink);
        let text_pos = pos2(rect.left() + pad_x + check_w + gap, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, ink);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    resp
}

fn submitted_badge_colors(tokens: &Tokens) -> (Color32, Color32) {
    if tokens.kind.is_dark() {
        let fill = mix_color(tokens.field, Color32::from_rgb(0x16, 0x3D, 0x2A), 0.45);
        (fill, Color32::from_rgb(0xE6, 0xF4, 0xEC))
    } else {
        let fill = mix_color(tokens.field, Color32::from_rgb(0xE2, 0xF3, 0xE8), 0.65);
        (fill, Color32::from_rgb(0x0F, 0x29, 0x1A))
    }
}

fn submitted_badge(ui: &mut Ui, tokens: &Tokens) {
    let emerald = semantic_emerald(tokens);
    let (fill, ink) = submitted_badge_colors(tokens);
    let pad_x = 9.0;
    let check_w = 10.0;
    let gap = 5.0;
    let galley = ui.painter().layout_no_wrap("Submitted".into(), FontId::proportional(12.0), ink);
    let size = vec2(pad_x * 2.0 + check_w + gap + galley.size().x, CONTROL_HEIGHT);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, emerald), StrokeKind::Inside);
        paint_checkmark(ui.painter(), pos2(rect.left() + pad_x + check_w * 0.5, rect.center().y), 4.0, emerald);
        ui.painter().galley(pos2(rect.left() + pad_x + check_w + gap, rect.center().y - galley.size().y * 0.5), galley, ink);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, false, "Submitted"));
    resp.on_hover_text("Your drawing has been accepted for this round");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeKind;
    use photocraft_engine::party::room::{Assignment, AssignmentView, MemberView};
    use photocraft_engine::party::{AssignmentId, DeviceId, GameId, Participant, ParticipantId, ProjectId, RoomId};

    fn make_participant(index: u8, name: &str) -> Participant {
        Participant {
            id: ParticipantId::new(&format!("{:032x}", index + 1)).unwrap(),
            device: DeviceId::new(&format!("{:032x}", index + 11)).unwrap(),
            display_name: name.into(),
        }
    }

    fn make_assignment(round: u8, player: ParticipantId, project_seed: u16) -> Assignment {
        Assignment {
            id: AssignmentId { game: GameId::new(&"3".repeat(32)).unwrap(), chain: 0, round },
            player,
            project: ProjectId::new(&format!("{project_seed:032x}")).unwrap(),
        }
    }

    fn make_room(mode: Mode, phase: Phase, round: u8, members: Vec<MemberView>, assignment: Option<AssignmentView>) -> RoomView {
        let moderator = members.first().map(|m| m.participant.id).unwrap();
        RoomView {
            id: RoomId::new(&"4".repeat(32)).unwrap(),
            revision: 1,
            epoch: u64::from(round) + 1,
            phase,
            round,
            mode,
            timer_ms: None,
            moderator,
            members,
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment,
            reveal: vec![],
        }
    }

    fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        let mut out = Vec::new();
        for clipped in shapes {
            match &clipped.shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(list) => {
                    for shape in list {
                        if let egui::Shape::Text(text) = shape {
                            out.push(text.galley.text().to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn setup_native_party_app(room: RoomView, profile: Participant) -> (tempfile::TempDir, PhotocraftApp) {
        let dir = tempfile::tempdir().unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.session.enable_local_projects(dir.path().join("drafts.sqlite3"), Default::default()).unwrap();
        app.session.enable_rooms(dir.path().join("rooms.sqlite3"), Default::default()).unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        app.session.rooms.status.paired = true;
        app.session.rooms.status.connected = true;
        app.session.rooms.status.polling = true;
        app.session.rooms.status.profile = Some(profile);
        app.session.rooms.status.room = Some(room);
        (dir, app)
    }

    #[test]
    fn reopened_note_uses_acknowledged_storage_instead_of_stale_ui_preferences() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        let initial_status = app.ui.status.clone();
        let actor = make_participant(0, "Artist");
        let assignment = AssignmentId { game: GameId::new(&"3".repeat(32)).unwrap(), chain: 0, round: 0 };
        let room = make_room(
            Mode::Animation { rotations: 2 },
            Phase::Drawing,
            0,
            vec![MemberView { participant: actor.clone(), connected: true, ready: true }],
            Some(AssignmentView {
                assignment: Assignment { id: assignment, player: actor.id, project: ProjectId::new(&"5".repeat(32)).unwrap() },
                submitted: false,
                reference: None,
            }),
        );
        app.ui.rooms.note = "Older preference snapshot".into();
        app.ui.rooms.note_assignment = Some(assignment);
        app.ui.rooms = serde_json::from_value(serde_json::to_value(&app.ui.rooms).unwrap()).unwrap();
        app.session.rooms.status.profile = Some(actor);
        app.session.rooms.status.room = Some(room.clone());
        app.session.rooms.status.note_draft = Some(photocraft_engine::rooms::NoteDraft { assignment, note: "Newer acknowledged note".into() });
        let ctx = egui::Context::default();
        ctx.run_ui(Default::default(), |ui| note_editor(&mut app, ui, &room)).textures_delta.clear();
        assert_eq!(app.ui.rooms.note, "Newer acknowledged note");
        assert_eq!(app.ui.rooms.note_ack, app.ui.rooms.note);
        assert_eq!(app.ui.status, initial_status, "A stale preference must not enqueue a write over acknowledged text");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn auto_open_fires_once_per_assignment_and_guards_unsaved_or_active_editing() {
        let alice = make_participant(0, "Alice");
        let bob = make_participant(1, "Bob");
        let a0 = make_assignment(0, alice.id, 10);
        let room = make_room(
            Mode::Animation { rotations: 2 },
            Phase::Drawing,
            0,
            vec![MemberView { participant: alice.clone(), connected: true, ready: true }, MemberView { participant: bob, connected: true, ready: true }],
            Some(AssignmentView { assignment: a0.clone(), submitted: false, reference: None }),
        );
        let (_dir, mut app) = setup_native_party_app(room, alice.clone());
        app.ui.rooms.open = true;

        // Safe: opens once, closes room lobby, sets round cue.
        sync_round_lifecycle(&mut app, 10.0);
        assert_eq!(app.ui.rooms.auto_opened_assignment, Some(a0.id));
        assert_eq!(app.ui.rooms.pending_round_guard, None);
        assert!(!app.ui.rooms.open);
        assert_eq!(app.ui.rooms.round_cue, Some((0, 10.0)));
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        assert!(is_active_party_drawing(&app));

        // Returning to Room does NOT re-open the same assignment.
        app.ui.rooms.open = true;
        sync_round_lifecycle(&mut app, 11.0);
        assert!(app.ui.rooms.open);
        assert_eq!(app.ui.rooms.round_cue, Some((0, 10.0)));

        // Switching to a saved solo doc while staying in the same assignment does NOT re-open.
        app.run("komaphone.project.new", json!({})).unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        let solo_id = app.session.active().unwrap().doc.id;
        assert!(!is_assigned(&app));
        sync_round_lifecycle(&mut app, 12.0);
        assert_eq!(app.session.active().unwrap().doc.id, solo_id);

        // Next round arrives while an unsaved solo stroke is pending -> guard instead of switching.
        app.session.execute("paint.stroke", json!({"points": [[20, 20], [80, 80]], "size": 10, "color": [0.1, 0.2, 0.3, 1.0], "seed": 1})).unwrap();
        assert!(!app.session.local_document_saved(solo_id));
        let a1 = make_assignment(1, alice.id, 11);
        let r = app.session.rooms.status.room.as_mut().unwrap();
        r.round = 1;
        r.assignment = Some(AssignmentView { assignment: a1.clone(), submitted: false, reference: Some(Reference::Missing) });
        sync_round_lifecycle(&mut app, 13.0);
        assert_eq!(app.ui.rooms.pending_round_guard, Some(a1.id));
        assert_eq!(app.ui.rooms.auto_opened_assignment, Some(a0.id));
        assert_eq!(app.session.active().unwrap().doc.id, solo_id);

        // Flush solo save, but active editing_in_progress still guards instead of switching.
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        assert!(app.session.local_document_saved(solo_id));
        app.ui.rooms.corpse_view.height_drag = Some(crate::komaphone_corpse::CorpseHeightDrag {
            doc_id: solo_id,
            start_height: 512,
            safe_min: 128,
            preview_height: 512,
            grab_offset_doc_y_tenths: 0,
            clamped_by_artwork: false,
            clamped_by_limit: None,
        });
        sync_round_lifecycle(&mut app, 14.0);
        assert_eq!(app.ui.rooms.pending_round_guard, Some(a1.id));
        assert_eq!(app.session.active().unwrap().doc.id, solo_id);

        // Leaving Drawing clears both tracking fields.
        app.ui.rooms.corpse_view.height_drag = None;
        app.session.rooms.status.room.as_mut().unwrap().phase = Phase::Reveal;
        sync_round_lifecycle(&mut app, 15.0);
        assert_eq!(app.ui.rooms.auto_opened_assignment, None);
        assert_eq!(app.ui.rooms.pending_round_guard, None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn pending_submit_queues_when_unsaved_fires_once_and_clears_on_error_or_submitted() {
        let alice = make_participant(0, "Alice");
        let bob = make_participant(1, "Bob");
        let a0 = make_assignment(0, alice.id, 20);
        let room = make_room(
            Mode::ExquisiteCorpse,
            Phase::Drawing,
            0,
            vec![MemberView { participant: alice.clone(), connected: true, ready: true }, MemberView { participant: bob, connected: true, ready: true }],
            Some(AssignmentView { assignment: a0.clone(), submitted: false, reference: None }),
        );
        let (_dir, mut app) = setup_native_party_app(room, alice);
        app.session.open_room_draft().unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        let doc_id = app.session.active().unwrap().doc.id;
        assert!(app.session.local_document_saved(doc_id));
        assert!(app.session.is_enabled("komaphone.room.submit"));

        // Dirty the assigned draft so local_document_saved is false.
        app.session.execute("paint.stroke", json!({"points": [[40, 40], [160, 140]], "size": 12, "color": [0.8, 0.2, 0.2, 1.0], "seed": 2})).unwrap();
        assert!(!app.session.local_document_saved(doc_id));
        assert!(!app.session.is_enabled("komaphone.room.submit"));

        // Click "Submit Drawing" in the 44 px banner while unsaved -> queues pending_submit.
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| party_banner(&mut app, ui)).textures_delta.clear();
        let submit_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.room.submit").expect("submit CTA rect");
        let p = submit_rect.center();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(p),
                    egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                    egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
                ],
                ..Default::default()
            },
            |ui| party_banner(&mut app, ui),
        )
        .textures_delta
        .clear();
        assert_eq!(app.ui.rooms.pending_submit, Some(a0.id));

        // While unsaved, sync keeps pending_submit queued without submitting.
        sync_round_lifecycle(&mut app, 2.0);
        assert_eq!(app.ui.rooms.pending_submit, Some(a0.id));
        assert!(!app.session.rooms.busy());

        // Error clears pending_submit cleanly.
        app.session.rooms.status.error = Some("temporary failure".into());
        sync_round_lifecycle(&mut app, 2.1);
        assert_eq!(app.ui.rooms.pending_submit, None);
        app.session.rooms.status.error = None;

        app.ui.rooms.pending_submit = Some(a0.id);
        app.session.rooms.set_submission_error("upload rejected");
        sync_round_lifecycle(&mut app, 2.2);
        assert_eq!(app.ui.rooms.pending_submit, None);
        app.session.rooms.clear_submission_error();

        // Already submitted clears pending_submit without dispatching.
        app.ui.rooms.pending_submit = Some(a0.id);
        app.session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().submitted = true;
        sync_round_lifecycle(&mut app, 2.3);
        assert_eq!(app.ui.rooms.pending_submit, None);
        app.session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().submitted = false;

        // Re-queue, flush local save, and verify editing_in_progress holds it until editing finishes.
        app.ui.rooms.pending_submit = Some(a0.id);
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        assert!(app.session.local_document_saved(doc_id));
        assert!(app.session.is_enabled("komaphone.room.submit"));
        app.ui.rooms.corpse_view.height_drag = Some(crate::komaphone_corpse::CorpseHeightDrag {
            doc_id,
            start_height: 512,
            safe_min: 128,
            preview_height: 512,
            grab_offset_doc_y_tenths: 0,
            clamped_by_artwork: false,
            clamped_by_limit: None,
        });
        sync_round_lifecycle(&mut app, 2.4);
        assert_eq!(app.ui.rooms.pending_submit, Some(a0.id));

        // Once editing ends, pending_submit clears before firing komaphone.room.submit once.
        app.ui.rooms.corpse_view.height_drag = None;
        sync_round_lifecycle(&mut app, 2.5);
        assert_eq!(app.ui.rooms.pending_submit, None);
        assert!(
            app.session.local_projects.has_pending() || app.session.rooms.busy() || app.session.rooms.submission_project().is_some(),
            "submission dispatch must start once local save is durable"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn party_banner_fits_1280x720_with_three_players_timer_presets_and_captions() {
        let alice = make_participant(0, "Artist One LongName");
        let bob = make_participant(1, "BartholomewTheThird");
        let cara = make_participant(2, "ClementineLongDisplay");
        let a1 = make_assignment(1, alice.id, 30);
        let mut room = make_room(
            Mode::ExquisiteCorpse,
            Phase::Drawing,
            1,
            vec![
                MemberView { participant: alice.clone(), connected: true, ready: true },
                MemberView { participant: bob, connected: true, ready: true },
                MemberView { participant: cara, connected: false, ready: true },
            ],
            Some(AssignmentView { assignment: a1.clone(), submitted: false, reference: Some(Reference::Missing) }),
        );
        room.deadline_ms = Some(current_unix_ms().unwrap_or(0).saturating_add(165_000));
        let (_dir, mut app) = setup_native_party_app(room, alice);
        app.custom_titlebar = true;
        app.session.open_room_draft().unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let caption_left_edge = 1280.0 - crate::titlebar::BUTTON_WIDTH * 3.0 - 8.0;
        for pending in [false, true] {
            if pending {
                app.session.execute("paint.stroke", json!({"points": [[30, 30], [90, 90]], "size": 8, "color": [0.1, 0.4, 0.7, 1.0], "seed": 9})).unwrap();
            }
            app.ui.rooms.pending_submit = pending.then_some(a1.id);
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            let mut last_shapes = Vec::new();
            for _ in 0..2 {
                let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                    party_banner(&mut app, ui);
                });
                last_shapes = out.shapes;
                out.textures_delta.clear();
            }
            let ids = [
                "party.backToRoom",
                "corpse.preset.256",
                "corpse.preset.512",
                "corpse.preset.1024",
                "party.refDrawer.toggle",
                "komaphone.mode.toggle",
                "komaphone.room.submit",
                "account.pill",
            ];
            let rects: Vec<(&str, Rect)> =
                ids.iter().map(|id| (*id, crate::komaphone_workspace::control_rect(&ctx, id).unwrap_or_else(|| panic!("missing rect {id}")))).collect();
            for (id, rect) in &rects {
                assert!(rect.width() > 20.0, "{id} too narrow: {rect:?}");
                assert!(rect.height() >= 20.0, "{id} too short: {rect:?}");
                assert!(rect.top() >= 0.0 && rect.bottom() <= BANNER_HEIGHT, "{id} outside 44px bar: {rect:?}");
                assert!(rect.left() >= 0.0 && rect.right() <= caption_left_edge, "{id} overlaps caption buttons ({caption_left_edge}): {rect:?}");
            }
            for pair in rects.windows(2) {
                let (la, ra) = pair[0];
                let (lb, rb) = pair[1];
                assert!(ra.right() <= rb.left() + 0.01, "overlap between {la} ({ra:?}) and {lb} ({rb:?}) (pending={pending})");
            }
            let texts = collect_shape_texts(&last_shapes);
            assert!(texts.iter().any(|t| t == "Corpse · Rd 2: Torso"), "missing round badge: {texts:?}");
            let expected_cta = if pending { "Saving & Submitting..." } else { "Submit Drawing" };
            assert!(texts.iter().any(|t| t == expected_cta), "missing CTA {expected_cta}: {texts:?}");
            assert!(!texts.iter().any(|t| t.to_ascii_lowercase().contains("submitted")), "must not fabricate submitted in banner: {texts:?}");
        }

        // Animation mode registers both party.banner.onion and komaphone.animation.onion when drawer is closed.
        app.ui.rooms.pending_submit = None;
        app.ui.rooms.ref_drawer_open = false;
        app.session.rooms.status.room.as_mut().unwrap().mode = Mode::Animation { rotations: 2 };
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::ProLight);
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| party_banner(&mut app, ui)).textures_delta.clear();
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "party.banner.onion").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.animation.onion").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "corpse.preset.256").is_none());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn corpse_preset_shrink_past_artwork_sets_pending_crop_and_opens_ref_drawer() {
        let alice = make_participant(0, "Alice");
        let bob = make_participant(1, "Bob");
        let a0 = make_assignment(0, alice.id, 40);
        let room = make_room(
            Mode::ExquisiteCorpse,
            Phase::Drawing,
            0,
            vec![MemberView { participant: alice.clone(), connected: true, ready: true }, MemberView { participant: bob, connected: true, ready: true }],
            Some(AssignmentView { assignment: a0, submitted: false, reference: None }),
        );
        let (_dir, mut app) = setup_native_party_app(room, alice);
        app.session.open_room_draft().unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        app.session.execute("paint.stroke", json!({"points": [[200, 420], [500, 440]], "size": 24, "color": [0.2, 0.3, 0.9, 1.0], "seed": 5})).unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        assert!(photocraft_engine::rooms::corpse::safe_min_height(&app.session.active().unwrap().doc) > 256);
        assert!(!app.ui.rooms.ref_drawer_open);
        assert!(app.ui.rooms.corpse_view.draft_height_sync.is_none());

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            party_banner(&mut app, ui);
            reference_panel(&mut app, ui);
        })
        .textures_delta
        .clear();
        let preset_256 = crate::komaphone_workspace::control_rect(&ctx, "corpse.preset.256").expect("256 preset rect");
        let p = preset_256.center();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(p),
                    egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                    egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
                ],
                ..Default::default()
            },
            |ui| {
                party_banner(&mut app, ui);
                reference_panel(&mut app, ui);
            },
        )
        .textures_delta
        .clear();

        assert_eq!(app.session.active().unwrap().doc.size.height, 512, "must not silently crop artwork");
        assert_eq!(app.ui.rooms.corpse_view.pending_crop_height, Some(256));
        assert!(app.ui.rooms.ref_drawer_open);
        assert!(crate::komaphone_workspace::control_rect(&ctx, "corpse.height.confirmCrop").is_some());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn waiting_overlay_renders_when_submitted_and_never_fabricates_peer_submitted() {
        let alice = make_participant(0, "Alice");
        let bob = make_participant(1, "Bob");
        let cara = make_participant(2, "Cara");
        let a0 = make_assignment(0, alice.id, 50);
        let mut room = make_room(
            Mode::Animation { rotations: 1 },
            Phase::Drawing,
            0,
            vec![
                MemberView { participant: alice.clone(), connected: true, ready: true },
                MemberView { participant: bob, connected: true, ready: true },
                MemberView { participant: cara, connected: false, ready: true },
            ],
            Some(AssignmentView { assignment: a0, submitted: true, reference: None }),
        );
        room.paused = Some(PauseReason::Disconnected);
        let (_dir, mut app) = setup_native_party_app(room, alice);
        // Open draft while unsubmitted, then flip to submitted to mirror accepted state.
        app.session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().submitted = false;
        app.session.open_room_draft().unwrap();
        app.session.flush_local_projects(std::time::Duration::from_secs(20)).unwrap();
        app.session.rooms.status.room.as_mut().unwrap().assignment.as_mut().unwrap().submitted = true;

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let mut last_shapes = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                party_banner(&mut app, ui);
                waiting_overlay(&mut app, ui.ctx());
            });
            last_shapes = out.shapes;
            out.textures_delta.clear();
        }
        let texts = collect_shape_texts(&last_shapes);
        assert!(texts.iter().any(|t| t == "Submitted! Waiting for friends..."), "{texts:?}");
        assert!(texts.iter().any(|t| t == "You · Submitted"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Online"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Disconnected"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Waiting for a disconnected player"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Resume"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Skip Cara with placeholder"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "End and keep incomplete game"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Open Party Room"), "{texts:?}");
        for peer in ["Bob", "Cara"] {
            assert!(!texts.iter().any(|t| t.contains(peer) && t.to_ascii_lowercase().contains("submitted")), "fabricated peer submit for {peer}: {texts:?}");
        }
        let room_btn = crate::komaphone_workspace::control_rect(&ctx, "party.waiting.room").expect("waiting room button");
        assert!(room_btn.top() > BANNER_HEIGHT, "waiting overlay must sit below 44px banner: {room_btn:?}");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "komaphone.room.submit").is_none());

        // Clicking "Open Party Room" opens the room and hides the waiting overlay on the next frame.
        let p = room_btn.center();
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(p),
                    egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                    egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
                ],
                ..Default::default()
            },
            |ui| waiting_overlay(&mut app, ui.ctx()),
        )
        .textures_delta
        .clear();
        assert!(app.ui.rooms.open);
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| waiting_overlay(&mut app, ui.ctx())).textures_delta.clear();
        assert!(crate::komaphone_workspace::control_rect(&ctx, "party.waiting.room").is_none());
    }

    #[test]
    fn round_cue_deadline_formatting_and_forget_party_controls() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.rooms.round_cue = Some((1, 10.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let mut last_shapes = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), time: Some(10.5), ..Default::default() }, |ui| {
                round_cue_overlay(&mut app, ui.ctx());
            });
            last_shapes = out.shapes;
            out.textures_delta.clear();
        }
        assert_eq!(app.ui.rooms.round_cue, Some((1, 10.0)));
        assert!(collect_shape_texts(&last_shapes).iter().any(|t| t == "Round 2 - Draw!"));

        // Clock reset (negative elapsed) clears immediately.
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), time: Some(9.5), ..Default::default() }, |ui| {
            round_cue_overlay(&mut app, ui.ctx());
        })
        .textures_delta
        .clear();
        assert_eq!(app.ui.rooms.round_cue, None);

        // Expiry clears after 1.8s.
        app.ui.rooms.round_cue = Some((0, 10.0));
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), time: Some(11.9), ..Default::default() }, |ui| {
            round_cue_overlay(&mut app, ui.ctx());
        })
        .textures_delta
        .clear();
        assert_eq!(app.ui.rooms.round_cue, None);

        assert_eq!(format_deadline_label(165_000, Some(0)), ("02:45".into(), false, true));
        assert_eq!(format_deadline_label(30_000, Some(0)), ("00:30".into(), true, true));
        assert_eq!(format_deadline_label(0, Some(5_000)), ("00:00".into(), true, false));
        assert_eq!(format_deadline_label(165_000, None), ("Timed".into(), false, false));

        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |_ui| {
            let clip = screen;
            let r = Rect::from_min_size(pos2(10.0, 10.0), vec2(40.0, 20.0));
            for id in PARTY_CONTROL_IDS.iter().chain(DRAWER_CONTROL_IDS.iter()) {
                crate::komaphone_workspace::remember_rect(&ctx, clip, id, r);
            }
            forget_party_controls(&ctx);
            for id in PARTY_CONTROL_IDS.iter().chain(DRAWER_CONTROL_IDS.iter()) {
                assert!(crate::komaphone_workspace::control_rect(&ctx, id).is_none(), "{id} should be forgotten");
            }
        })
        .textures_delta
        .clear();
    }

    #[test]
    fn emerald_cta_and_submitted_badge_meet_wcag_aa_contrast_across_all_themes() {
        let luminance = |c: Color32| -> f64 {
            let chan = |v: u8| {
                let s = f64::from(v) / 255.0;
                if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * chan(c.r()) + 0.7152 * chan(c.g()) + 0.0722 * chan(c.b())
        };
        let contrast = |a: Color32, b: Color32| -> f64 {
            let (la, lb) = (luminance(a), luminance(b));
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        };
        for kind in ThemeKind::ALL {
            let tokens = Tokens::for_kind(kind);
            for (hovered, pressed) in [(false, false), (true, false), (false, true)] {
                let fill = emerald_cta_fill(&tokens, hovered, pressed);
                let ratio = contrast(Color32::WHITE, fill);
                assert!(ratio >= 4.5, "{kind:?} hovered={hovered} pressed={pressed} CTA contrast {ratio:.2} < 4.5");
            }
            let (badge_fill, badge_ink) = submitted_badge_colors(&tokens);
            let badge_ratio = contrast(badge_ink, badge_fill);
            assert!(badge_ratio >= 4.5, "{kind:?} Submitted badge contrast {badge_ratio:.2} < 4.5");
        }
    }
}

#[cfg(test)]
#[path = "komaphone_game_view_tests.rs"]
mod independent_tests;
