//! Dedicated Full-Window Party Reveal Stage for finished Animation and Exquisite Corpse games.
//!
//! Styled in Krita 5's matte neutral desktop grammar via [`theme::Tokens`]: flat neutral surfaces,
//! crisp 1 px borders, 3–4 px corners, restrained blue accent, and calm emerald strictly on
//! semantic Saved badges. Every action routes through the existing engine command seam.

use egui::{
    Align, Color32, CornerRadius, CursorIcon, Direction, FontId, Layout, Margin, Pos2, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};
use photocraft_engine::party::gallery::GalleryContent;
use photocraft_engine::party::room::{Phase, RevealedEntry, RoomView};
use photocraft_engine::party::{GameId, Mode, ProjectId};
use serde_json::{Value, json};

use crate::komaphone_account::semantic_emerald;
use crate::komaphone_gallery::{GallerySection, ScrubSliderSpec, find_saved_game, labeled_scrub_slider, preview_texture};
use crate::komaphone_rooms::RevealPendingAction;
use crate::komaphone_workspace::{forget_rect, forget_rects, home_back_button, open_home, remember};
use crate::{PhotocraftApp, theme::Tokens};

const TOP_BAR_HEIGHT: f32 = 48.0;
const BOTTOM_BAR_HEIGHT: f32 = 40.0;
const CARD_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const REPLAY_SPEEDS: &[(f32, &str)] = &[(0.5, "0.5x"), (1.0, "1x"), (2.0, "2x"), (4.0, "4x")];
const UNAVAILABLE_GALLERY_NOTICE: &str = "Saving and timelapse replay require local gallery storage.";

const REVEAL_CONTROL_IDS: &[&str] = &[
    "reveal.home",
    "reveal.export",
    "reveal.remix",
    "reveal.openGallery",
    "reveal.mode.animation",
    "reveal.mode.timelapse",
    "reveal.mode.creature",
    "reveal.mode.partReplay",
    "reveal.partReplay.0",
    "reveal.partReplay.1",
    "reveal.partReplay.2",
    "reveal.replay.play",
    "reveal.replay.frame",
    "reveal.replay.step",
    "reveal.room",
    "reveal.returnHome",
    "corpse.reveal.fit",
    "corpse.reveal.zoomIn",
    "corpse.reveal.zoomOut",
    "corpse.reveal.head",
    "corpse.reveal.torso",
    "corpse.reveal.full",
    "corpse.reveal.stage",
    "corpse.inspect.full",
    "corpse.inspect.0",
    "corpse.inspect.1",
    "corpse.inspect.2",
    "komaphone.animation.play",
    "komaphone.animation.loop",
    "komaphone.animation.speed",
    "komaphone.animation.frame",
    "komaphone.animation.notes",
    "komaphone.gallery.download",
    "komaphone.room.next",
    "komaphone.room.archive",
];

#[derive(Clone, Debug)]
struct RevealLocalState {
    game: Option<GameId>,
    list_requested: bool,
    download_requested: Option<(GameId, RevealPendingAction)>,
    saw_downloading: bool,
    download_idle_frames: u8,
    open_requested: Option<(ProjectId, RevealPendingAction)>,
    notice: Option<String>,
    replay_playing: bool,
    replay_step: usize,
    replay_speed: f32,
    replay_last_time: Option<f64>,
    replay_accum_ms: f64,
    replay_requested: Option<(ProjectId, u8, u8, Option<usize>)>,
}

impl Default for RevealLocalState {
    fn default() -> Self {
        Self {
            game: None,
            list_requested: false,
            download_requested: None,
            saw_downloading: false,
            download_idle_frames: 0,
            open_requested: None,
            notice: None,
            replay_playing: false,
            replay_step: 0,
            replay_speed: 1.0,
            replay_last_time: None,
            replay_accum_ms: 0.0,
            replay_requested: None,
        }
    }
}

impl RevealLocalState {
    fn reset_pending_requests(&mut self) {
        self.download_requested = None;
        self.saw_downloading = false;
        self.download_idle_frames = 0;
        self.open_requested = None;
        self.notice = None;
    }

    fn reset_replay_cursor(&mut self) {
        self.replay_playing = false;
        self.replay_step = 0;
        self.replay_accum_ms = 0.0;
        self.replay_last_time = None;
        self.replay_requested = None;
    }
}

fn local_state_id() -> egui::Id {
    egui::Id::unique("komaphone-reveal-local-state")
}

fn load_local_state(ctx: &egui::Context, game: Option<GameId>) -> RevealLocalState {
    let mut state = ctx.data(|data| data.get_temp::<RevealLocalState>(local_state_id())).unwrap_or_default();
    if state.game != game {
        state = RevealLocalState { game, ..Default::default() };
    }
    state
}

fn store_local_state(ctx: &egui::Context, state: RevealLocalState) {
    ctx.data_mut(|data| data.insert_temp(local_state_id(), state));
}

fn first_reveal_game(room: &RoomView) -> Option<GameId> {
    room.reveal.first().map(|entry| match entry {
        RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment.id.game,
    })
}

fn current_reveal_chain(app: &PhotocraftApp, mode: Mode) -> u8 {
    match mode {
        Mode::Animation { .. } => app.ui.rooms.animation.chain,
        Mode::ExquisiteCorpse => app.ui.rooms.corpse_view.chain,
    }
}

fn run(app: &mut PhotocraftApp, id: &str, params: Value) {
    if let Err(error) = app.run(id, params) {
        app.ui.status = error;
    }
}

fn queue_pending_action(app: &mut PhotocraftApp, ctx: &egui::Context, game: Option<GameId>, action: RevealPendingAction) {
    let mut local = load_local_state(ctx, game);
    local.reset_pending_requests();
    if !app.session.gallery.available() {
        local.notice = Some(UNAVAILABLE_GALLERY_NOTICE.into());
        app.ui.rooms.reveal_pending_action = None;
        if action == RevealPendingAction::Timelapse {
            app.ui.rooms.reveal_timelapse_active = false;
        }
        store_local_state(ctx, local);
        return;
    }
    if action == RevealPendingAction::Timelapse {
        app.ui.rooms.animation.pause();
        local.reset_replay_cursor();
    }
    app.ui.rooms.reveal_pending_action = Some(action);
    store_local_state(ctx, local);
    ctx.request_repaint();
}

fn active_matches_game(app: &PhotocraftApp, project_id: ProjectId) -> bool {
    !app.session.gallery.active_draft && app.session.gallery.active.as_ref().is_some_and(|active| active.id == project_id)
}

fn sync_reveal_gallery(app: &mut PhotocraftApp, ctx: &egui::Context, game: GameId, mode: Mode) {
    if app.session.gallery.opened_document {
        app.session.gallery.opened_document = false;
        app.ui.gallery.open = false;
        app.ui.komaphone.home_open = false;
        app.ui.rooms.view_reveal = false;
        app.ui.rooms.reveal_timelapse_active = false;
        app.ui.rooms.reveal_pending_action = None;
        app.ui.rooms.corpse_view.isolated_part = None;
        return;
    }

    let mut local = load_local_state(ctx, Some(game));

    if !app.session.gallery.available() {
        if app.ui.rooms.reveal_pending_action.is_some() || app.ui.rooms.reveal_timelapse_active {
            local.notice = Some(UNAVAILABLE_GALLERY_NOTICE.into());
            app.ui.rooms.reveal_pending_action = None;
            app.ui.rooms.reveal_timelapse_active = false;
        }
        store_local_state(ctx, local);
        return;
    }

    if !local.list_requested
        && app.session.gallery.items.is_empty()
        && !app.session.gallery.busy()
        && !app.session.gallery.downloading
        && app.session.is_enabled("komaphone.gallery.list")
    {
        local.list_requested = true;
        run(app, "komaphone.gallery.list", json!({}));
        store_local_state(ctx, local);
        return;
    }

    let saved_id = find_saved_game(app, game);
    if app.ui.rooms.reveal_timelapse_active && app.ui.rooms.reveal_pending_action.is_none() && saved_id.is_none_or(|id| !active_matches_game(app, id)) {
        app.ui.rooms.reveal_pending_action = Some(RevealPendingAction::Timelapse);
    }

    let Some(action) = app.ui.rooms.reveal_pending_action else {
        local.download_requested = None;
        local.saw_downloading = false;
        local.download_idle_frames = 0;
        local.open_requested = None;
        store_local_state(ctx, local);
        return;
    };

    if let Some(project_id) = saved_id
        && active_matches_game(app, project_id)
    {
        match action {
            RevealPendingAction::Timelapse => {
                app.ui.rooms.reveal_timelapse_active = true;
                app.ui.rooms.reveal_pending_action = None;
                local.reset_pending_requests();
                local.replay_requested = None;
            }
            RevealPendingAction::Export => {
                app.ui.rooms.reveal_pending_action = None;
                app.ui.rooms.reveal_timelapse_active = false;
                app.ui.rooms.view_reveal = false;
                app.ui.rooms.corpse_view.isolated_part = None;
                app.ui.gallery.section = GallerySection::Completed;
                app.ui.gallery.reset_viewer();
                app.ui.gallery.open = true;
                app.ui.komaphone.home_open = false;
                local.reset_pending_requests();
            }
            RevealPendingAction::Remix => {
                if !app.session.gallery.busy() {
                    let chain = current_reveal_chain(app, mode);
                    app.ui.rooms.reveal_pending_action = None;
                    local.reset_pending_requests();
                    match app.run("komaphone.gallery.remix", json!({"chain": chain})) {
                        Ok(_) => {
                            app.ui.gallery.section = GallerySection::Completed;
                            app.ui.gallery.reset_viewer();
                            app.ui.gallery.open = true;
                            app.ui.rooms.view_reveal = false;
                            app.ui.rooms.reveal_timelapse_active = false;
                            app.ui.rooms.corpse_view.isolated_part = None;
                            app.ui.komaphone.home_open = false;
                        }
                        Err(error) => {
                            app.ui.status = error.clone();
                            local.notice = Some(error);
                        }
                    }
                }
            }
        }
        store_local_state(ctx, local);
        return;
    }

    if let Some(project_id) = saved_id {
        if !app.session.gallery.busy() {
            if local.open_requested != Some((project_id, action)) {
                local.open_requested = Some((project_id, action));
                if let Err(error) = app.run("komaphone.gallery.open", json!({"entry": project_id, "draft": false})) {
                    app.ui.status = error.clone();
                    local.notice = Some(error);
                    app.ui.rooms.reveal_pending_action = None;
                }
            } else if let Some(error) = app.session.gallery.error.clone() {
                local.notice = Some(error);
                app.ui.rooms.reveal_pending_action = None;
            }
        }
        store_local_state(ctx, local);
        return;
    }

    if app.session.gallery.downloading {
        local.saw_downloading = true;
        local.download_idle_frames = 0;
        local.notice = Some("Saving game locally...".into());
        store_local_state(ctx, local);
        return;
    }

    if !app.session.gallery.busy() {
        if local.download_requested != Some((game, action)) {
            local.download_requested = Some((game, action));
            local.saw_downloading = false;
            local.download_idle_frames = 0;
            local.notice = Some("Saving game locally...".into());
            if let Err(error) = app.run("komaphone.gallery.download", json!({"game": game})) {
                app.ui.status = error.clone();
                local.notice = Some(error);
                app.ui.rooms.reveal_pending_action = None;
            }
        } else if let Some(error) = app.session.gallery.error.clone() {
            local.notice = Some(error);
            app.ui.rooms.reveal_pending_action = None;
        } else {
            local.download_idle_frames = local.download_idle_frames.saturating_add(1);
            if local.download_idle_frames >= 2 {
                app.ui.rooms.reveal_pending_action = None;
                if local.saw_downloading {
                    local.notice = None;
                } else {
                    local.notice = Some("Could not save the game locally yet. Try again.".into());
                }
                if action == RevealPendingAction::Timelapse {
                    app.ui.rooms.reveal_timelapse_active = false;
                }
            }
        }
    }
    store_local_state(ctx, local);
}

/// Clear all stale hit-rects from Party Reveal Stage controls when Reveal is not active.
pub fn forget_controls(ctx: &egui::Context) {
    forget_rects(ctx, REVEAL_CONTROL_IDS.iter().copied());
    for i in 0..photocraft_engine::party::MAX_PLAYERS {
        forget_rect(ctx, &format!("corpse.chain.{i}"));
        forget_rect(ctx, &format!("komaphone.animation.chain.{i}"));
    }
}

/// Dedicated 48 px custom-titlebar-integrated Krita-matte top bar for the Party Reveal Stage.
pub fn top_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    let room_info = app.session.rooms.status.room.as_ref().map(|room| (room.mode, first_reveal_game(room)));
    let game = room_info.and_then(|(_, game)| game);
    let mode_label = room_info.map(|(mode, _)| match mode {
        Mode::Animation { .. } => "Animation",
        Mode::ExquisiteCorpse => "Exquisite Corpse",
    });
    let is_saved = game.is_some_and(|g| find_saved_game(app, g).is_some());
    let downloading = app.session.gallery.downloading;

    egui::Panel::top("komaphone-reveal-header")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), TOP_BAR_HEIGHT))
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
                    let home_btn = home_back_button(ui, true).on_hover_text("Return to Komaphone Home");
                    remember(ui, "reveal.home", &home_btn);
                    if home_btn.clicked() {
                        app.ui.rooms.view_reveal = false;
                        app.ui.rooms.reveal_timelapse_active = false;
                        app.ui.rooms.reveal_pending_action = None;
                        app.ui.rooms.corpse_view.isolated_part = None;
                        open_home(app);
                    }
                    ui.label(RichText::new("Finished Game").strong().size(14.5).color(tokens.text));
                    if let Some(label) = mode_label {
                        mode_pill(ui, label, &tokens);
                    }
                    ui.cursor().left()
                })
                .inner;

            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 8.0 } else { full.right() };
            let right_rect = Rect::from_min_max(pos2(left_end.min(right_edge), full.top()), pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)));
            right_ui.spacing_mut().item_spacing.x = 6.0;

            crate::komaphone_account::pill(app, &mut right_ui);
            right_ui.add_space(2.0);

            let open_gallery = secondary_button(&mut right_ui, "Open Gallery", true, &tokens).on_hover_text("Open your local Gallery");
            remember(&right_ui, "reveal.openGallery", &open_gallery);
            if open_gallery.clicked() {
                app.ui.rooms.reveal_timelapse_active = false;
                app.ui.rooms.reveal_pending_action = None;
                app.ui.rooms.corpse_view.isolated_part = None;
                crate::komaphone_gallery::open(app);
            }

            let remix_enabled = game.is_some();
            let remix =
                secondary_button(&mut right_ui, "Remix", remix_enabled, &tokens).on_hover_text("Create an independent editable copy of the current chain");
            remember(&right_ui, "reveal.remix", &remix);
            if remix.clicked() {
                queue_pending_action(app, ui.ctx(), game, RevealPendingAction::Remix);
            }

            let export_enabled = game.is_some();
            let export = secondary_button(&mut right_ui, "Export", export_enabled, &tokens)
                .on_hover_text("Open this saved game in Gallery to export GIF, PNG, or an editable archive");
            remember(&right_ui, "reveal.export", &export);
            if export.clicked() {
                queue_pending_action(app, ui.ctx(), game, RevealPendingAction::Export);
            }

            if is_saved {
                let badge = saved_emerald_badge(&mut right_ui, &tokens).on_hover_text("Saved offline in Gallery > Completed");
                remember(&right_ui, "komaphone.gallery.download", &badge);
            } else if downloading {
                let saving = secondary_button(&mut right_ui, "Saving...", false, &tokens).on_disabled_hover_text("Downloading originals to your local Gallery");
                remember(&right_ui, "komaphone.gallery.download", &saving);
            } else {
                let can_save = game.is_some() && app.session.is_enabled("komaphone.gallery.download");
                let save = primary_button(&mut right_ui, "Save to Gallery", can_save, &tokens)
                    .on_hover_text("Download and save this finished game offline to Gallery")
                    .on_disabled_hover_text("Saving requires local gallery storage");
                remember(&right_ui, "komaphone.gallery.download", &save);
                if save.clicked()
                    && let Some(g) = game
                {
                    run(app, "komaphone.gallery.download", json!({"game": g}));
                }
            }

            let right_start = right_ui.cursor().right();
            let drag_l = (left_end + 6.0).min(right_start);
            let drag_r = (right_start - 6.0).max(drag_l);
            let drag_rect = Rect::from_x_y_ranges(drag_l..=drag_r, full.y_range());
            ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), drag_rect));
            if drag_rect.width() > 4.0 {
                let drag_resp = ui.interact(drag_rect, egui::Id::unique("komaphone-reveal-drag"), Sense::click_and_drag());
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

/// Full-window Party Reveal Stage body: mode switcher, viewer (animation/corpse/timelapse),
/// collapsible handoff notes drawer, and quiet bottom action bar.
pub fn show(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let Some(room) = app.session.rooms.status.room.clone() else {
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new("No finished game to display.").color(tokens.text_dim));
        });
        return;
    };
    let Some(game) = first_reveal_game(&room) else {
        ui.centered_and_justified(|ui| {
            ui.label(RichText::new("No finished game to display.").color(tokens.text_dim));
        });
        return;
    };

    if app.ui.rooms.restored_reveal != Some(game) {
        app.ui.rooms.animation.game = Some(game);
        app.ui.rooms.animation.pause();
        app.ui.rooms.animation.show_notes = false;
        app.ui.rooms.corpse_view.game = Some(game);
        app.ui.rooms.corpse_view.isolated_part = None;
        app.ui.rooms.corpse_view.reset_reveal_view();
        app.ui.rooms.reveal_timelapse_active = false;
        app.ui.rooms.reveal_pending_action = None;
        app.ui.rooms.reveal_part_replay_index = 0;
        if let Some(position) = app.session.rooms.status.reveal_position.as_ref().filter(|p| p.game == game) {
            app.ui.rooms.animation.chain = position.chain;
            app.ui.rooms.animation.frame = usize::from(position.frame);
            app.ui.rooms.animation.fps = position.fps;
            app.ui.rooms.animation.looping = position.looping;
            app.ui.rooms.corpse_view.chain = position.chain;
            app.ui.rooms.corpse_view.visible_parts = position.visible_parts;
        } else {
            app.ui.rooms.animation.chain = 0;
            app.ui.rooms.animation.frame = 0;
            app.ui.rooms.corpse_view.chain = 0;
            app.ui.rooms.corpse_view.visible_parts = 1;
        }
        app.ui.rooms.restored_reveal = Some(game);
    }

    sync_reveal_gallery(app, ui.ctx(), game, room.mode);

    let full = ui.max_rect();
    let bottom_h = BOTTOM_BAR_HEIGHT.min(full.height());
    let body_rect = Rect::from_min_max(full.min, pos2(full.right(), (full.bottom() - bottom_h).max(full.top())));
    let bottom_rect = Rect::from_min_max(pos2(full.left(), body_rect.bottom()), full.max);

    let mut local = load_local_state(ui.ctx(), Some(game));
    let saved_id = find_saved_game(app, game);

    ui.scope_builder(egui::UiBuilder::new().max_rect(body_rect), |ui| {
        ui.set_clip_rect(body_rect);
        egui::Frame::NONE.inner_margin(Margin::symmetric(16, 10)).show(ui, |ui| {
            ui.set_min_size(vec2((body_rect.width() - 32.0).max(1.0), (body_rect.height() - 20.0).max(1.0)));

            render_mode_bar(app, ui, &room, saved_id, &mut local, &tokens);

            if let Some(notice) = local.notice.clone() {
                ui.add_space(6.0);
                render_notice_banner(ui, &notice, tokens.accent_border, &tokens);
            }
            if let Some(error) = app.session.gallery.error.clone()
                && local.notice.as_deref() != Some(error.as_str())
            {
                ui.add_space(6.0);
                render_notice_banner(ui, &error, tokens.danger, &tokens);
            }
            if let Some(error) = app.session.rooms.media.error.clone() {
                ui.add_space(6.0);
                render_notice_banner(ui, &error, tokens.warning, &tokens);
            }

            ui.add_space(8.0);

            let preparing_timelapse = app.ui.rooms.reveal_timelapse_active || app.ui.rooms.reveal_pending_action == Some(RevealPendingAction::Timelapse);
            if app.ui.rooms.reveal_timelapse_active {
                forget_rects(ui.ctx(), ["corpse.reveal.stage", "corpse.inspect.full", "corpse.inspect.0", "corpse.inspect.1", "corpse.inspect.2"]);
                if let Some(project_id) = saved_id
                    && active_matches_game(app, project_id)
                {
                    show_inline_replay(app, ui, &room, project_id, &mut local, &tokens);
                } else {
                    forget_rects(ui.ctx(), ["reveal.replay.play", "reveal.replay.frame", "reveal.replay.step"]);
                    show_preparing_card(app, ui, &tokens);
                }
                app.ui.rooms.requested_notes = None;
            } else if preparing_timelapse && app.session.gallery.available() {
                forget_rects(
                    ui.ctx(),
                    [
                        "reveal.replay.play",
                        "reveal.replay.frame",
                        "reveal.replay.step",
                        "corpse.reveal.stage",
                        "corpse.inspect.full",
                        "corpse.inspect.0",
                        "corpse.inspect.1",
                        "corpse.inspect.2",
                    ],
                );
                show_preparing_card(app, ui, &tokens);
                app.ui.rooms.requested_notes = None;
            } else {
                forget_rects(ui.ctx(), ["reveal.replay.play", "reveal.replay.frame", "reveal.replay.step"]);
                let ctx = ui.ctx().clone();
                match room.mode {
                    Mode::Animation { .. } => {
                        egui::ScrollArea::vertical().id_salt("komaphone-reveal-anim-scroll").auto_shrink([false, false]).show(ui, |ui| {
                            let show_notes = crate::komaphone_animation::reveal(ui, &mut app.ui.rooms.animation, &room, &mut app.session.rooms.media);
                            if show_notes {
                                ui.add_space(8.0);
                                render_notes_drawer(app, ui, &room, game, &tokens);
                            } else {
                                app.ui.rooms.requested_notes = None;
                            }
                        });
                    }
                    Mode::ExquisiteCorpse => {
                        crate::komaphone_corpse::reveal(ui, &room, &mut app.ui.rooms.corpse_view, &mut |hash| {
                            crate::komaphone_game_view::texture_or_decode(&mut app.session.rooms.media, &ctx, hash)
                        });
                        app.ui.rooms.requested_notes = None;
                    }
                }
            }
        });
    });

    store_local_state(ui.ctx(), local);

    ui.scope_builder(egui::UiBuilder::new().max_rect(bottom_rect), |ui| {
        render_bottom_bar(app, ui, &room, bottom_rect, &tokens);
    });

    persist_reveal_position(app, ui, &room, game);
}

fn render_mode_bar(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, saved_id: Option<ProjectId>, local: &mut RevealLocalState, tokens: &Tokens) {
    let timelapse_selected = app.ui.rooms.reveal_timelapse_active || app.ui.rooms.reveal_pending_action == Some(RevealPendingAction::Timelapse);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (primary_label, primary_id, secondary_label, secondary_id) = match room.mode {
            Mode::Animation { .. } => ("Watch Animation", "reveal.mode.animation", "Drawing Timelapse", "reveal.mode.timelapse"),
            Mode::ExquisiteCorpse => ("Full Creature", "reveal.mode.creature", "Part Replay", "reveal.mode.partReplay"),
        };

        egui::Frame::NONE
            .fill(tokens.card)
            .stroke(Stroke::new(1.0, tokens.card_border))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .inner_margin(Margin::same(2))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let first_btn = segmented_button(ui, primary_label, !timelapse_selected, tokens);
                    remember(ui, primary_id, &first_btn);
                    if first_btn.clicked() {
                        app.ui.rooms.reveal_timelapse_active = false;
                        app.ui.rooms.reveal_pending_action = None;
                        local.reset_pending_requests();
                        local.replay_playing = false;
                    }
                    let second_btn = segmented_button(ui, secondary_label, timelapse_selected, tokens);
                    remember(ui, secondary_id, &second_btn);
                    if second_btn.clicked() {
                        activate_timelapse_mode(app, ui.ctx(), saved_id, local);
                    }
                });
            });

        if room.mode == Mode::ExquisiteCorpse && timelapse_selected {
            ui.add_space(6.0);
            app.ui.rooms.reveal_part_replay_index = app.ui.rooms.reveal_part_replay_index.min(2);
            let mut selected_part = app.ui.rooms.reveal_part_replay_index;
            for (index, label) in [(0u8, "Head"), (1, "Torso"), (2, "Legs")] {
                let btn = selectable_chip(ui, label, selected_part == index, tokens);
                remember(ui, &format!("reveal.partReplay.{index}"), &btn);
                if btn.clicked() {
                    selected_part = index;
                }
            }
            if selected_part != app.ui.rooms.reveal_part_replay_index {
                app.ui.rooms.reveal_part_replay_index = selected_part;
                local.reset_replay_cursor();
            }
        }

        if room.phase == Phase::Archived {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                mode_pill(ui, "Archived", tokens);
            });
        }
    });
}

fn activate_timelapse_mode(app: &mut PhotocraftApp, ctx: &egui::Context, saved_id: Option<ProjectId>, local: &mut RevealLocalState) {
    local.reset_pending_requests();
    if !app.session.gallery.available() {
        local.notice = Some(UNAVAILABLE_GALLERY_NOTICE.into());
        app.ui.rooms.reveal_pending_action = None;
        app.ui.rooms.reveal_timelapse_active = false;
        return;
    }
    app.ui.rooms.animation.pause();
    app.ui.rooms.corpse_view.isolated_part = None;
    local.reset_replay_cursor();
    if let Some(project_id) = saved_id
        && active_matches_game(app, project_id)
    {
        app.ui.rooms.reveal_timelapse_active = true;
        app.ui.rooms.reveal_pending_action = None;
    } else {
        app.ui.rooms.reveal_pending_action = Some(RevealPendingAction::Timelapse);
        app.ui.rooms.reveal_timelapse_active = false;
        ctx.request_repaint();
    }
}

fn show_preparing_card(app: &PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let avail = ui.available_size();
    let stage_rect = Rect::from_min_size(ui.cursor().min, vec2(avail.x.max(1.0), avail.y.max(200.0)));
    ui.allocate_exact_size(stage_rect.size(), Sense::hover());
    let painter = ui.painter_at(stage_rect);
    painter.rect(stage_rect, CornerRadius::same(CARD_RADIUS), tokens.card, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    ui.scope_builder(egui::UiBuilder::new().max_rect(stage_rect).layout(Layout::centered_and_justified(Direction::TopDown)), |ui| {
        egui::Frame::NONE
            .fill(tokens.field)
            .stroke(Stroke::new(1.0, tokens.field_border))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .inner_margin(Margin::symmetric(24, 18))
            .show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    if app.session.gallery.downloading || app.session.gallery.busy() {
                        ui.spinner();
                        ui.add_space(8.0);
                    }
                    ui.label(RichText::new("Preparing drawing timelapse...").strong().size(13.5).color(tokens.text));
                    ui.add_space(4.0);
                    let subtitle = if app.session.gallery.downloading {
                        "Downloading this game to your local Gallery so its drawing steps can play back."
                    } else {
                        "Opening the saved local copy of this game."
                    };
                    ui.label(RichText::new(subtitle).size(12.0).color(tokens.text_dim));
                    if app.session.gallery.downloading && app.session.gallery.download_bytes > 0 {
                        ui.add_space(8.0);
                        let ratio = (app.session.gallery.downloaded_bytes as f32 / app.session.gallery.download_bytes as f32).clamp(0.0, 1.0);
                        ui.add_sized([240.0, 14.0], egui::ProgressBar::new(ratio).show_percentage());
                    }
                });
            });
    });
}

fn selected_entry_missing(app: &PhotocraftApp, chain: u8, frame: u8) -> bool {
    let Some(manifest) = app.session.gallery.active.as_ref() else {
        return false;
    };
    matches!(
        &manifest.content,
        GalleryContent::Game { room }
            if room.reveal.iter().any(|entry| matches!(entry, RevealedEntry::Missing { assignment, .. } if assignment.id.chain == chain && assignment.id.round == frame))
    )
}

fn reveal_frame_artist(room: &RoomView, chain: u8, frame: u8) -> Option<&str> {
    let player = room.reveal.iter().find_map(|entry| {
        let assignment = match entry {
            RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment,
        };
        (assignment.id.chain == chain && assignment.id.round == frame).then_some(assignment.player)
    })?;
    room.members.iter().find(|m| m.participant.id == player).map(|m| m.participant.display_name.as_str())
}

fn render_speed_chips(ui: &mut Ui, replay_speed: &mut f32, tokens: &Tokens) {
    ui.label(RichText::new("Speed").size(12.0).color(tokens.text_dim));
    for &(speed, label) in REPLAY_SPEEDS {
        let active = (*replay_speed - speed).abs() < 0.01;
        let chip = selectable_chip(ui, label, active, tokens);
        if chip.clicked() {
            *replay_speed = speed;
        }
    }
}

fn show_inline_replay(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, project_id: ProjectId, local: &mut RevealLocalState, tokens: &Tokens) {
    let (chain, frame, anim_frames) = match room.mode {
        Mode::Animation { .. } => {
            if usize::from(app.ui.rooms.animation.chain) >= room.members.len() {
                app.ui.rooms.animation.chain = 0;
                app.ui.rooms.animation.frame = 0;
            }
            let frames = room.mode.rounds(room.members.len()).unwrap_or(1).max(1);
            app.ui.rooms.animation.frame = app.ui.rooms.animation.frame.min(usize::from(frames.saturating_sub(1)));
            let row_right = ui.max_rect().right();
            let chain_row = ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                for (index, member) in room.members.iter().enumerate().take(photocraft_engine::party::MAX_PLAYERS) {
                    let selected = usize::from(app.ui.rooms.animation.chain) == index;
                    let btn = selectable_chip(ui, &format!("{}’s chain", member.participant.display_name), selected, tokens);
                    remember(ui, &format!("komaphone.animation.chain.{index}"), &btn);
                    if btn.clicked() && !selected {
                        app.ui.rooms.animation.chain = index as u8;
                        app.ui.rooms.animation.frame = 0;
                        local.reset_replay_cursor();
                        if app.session.gallery.available() {
                            app.session.gallery.replay = None;
                        }
                    }
                }
                ui.cursor().left()
            });
            for stale in room.members.len()..photocraft_engine::party::MAX_PLAYERS {
                forget_rect(ui.ctx(), &format!("komaphone.animation.chain.{stale}"));
            }
            let cur_chain = app.ui.rooms.animation.chain;
            let cur_frame = app.ui.rooms.animation.frame as u8;
            let artist = reveal_frame_artist(room, cur_chain, cur_frame).unwrap_or("Unknown artist");
            let caption = format!("Frame {} of {frames} · {artist}", usize::from(cur_frame).saturating_add(1));
            let right_min_x = (chain_row.inner + 12.0).min(row_right);
            let right_rect = Rect::from_min_max(pos2(right_min_x, chain_row.response.rect.top()), pos2(row_right, chain_row.response.rect.bottom()));
            if chain_row.response.rect.height() <= 34.0 && right_rect.width() >= 140.0 {
                ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)), |ui| {
                    ui.label(RichText::new(caption).size(12.0).color(tokens.text_dim));
                });
            } else {
                ui.add_space(2.0);
                ui.label(RichText::new(caption).size(12.0).color(tokens.text_dim));
            }
            (cur_chain, cur_frame, Some(frames))
        }
        Mode::ExquisiteCorpse => {
            if usize::from(app.ui.rooms.corpse_view.chain) >= room.members.len() {
                app.ui.rooms.corpse_view.select_chain(0);
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                for index in 0..room.members.len().min(photocraft_engine::party::MAX_PLAYERS) {
                    let selected = usize::from(app.ui.rooms.corpse_view.chain) == index;
                    let btn = selectable_chip(ui, &format!("Creature {}", index + 1), selected, tokens);
                    remember(ui, &format!("corpse.chain.{index}"), &btn);
                    if btn.clicked() && !selected {
                        app.ui.rooms.corpse_view.select_chain(index as u8);
                        local.reset_replay_cursor();
                    }
                }
                for stale in room.members.len()..photocraft_engine::party::MAX_PLAYERS {
                    forget_rect(ui.ctx(), &format!("corpse.chain.{stale}"));
                }
            });
            app.ui.rooms.reveal_part_replay_index = app.ui.rooms.reveal_part_replay_index.min(2);
            (app.ui.rooms.corpse_view.chain, app.ui.rooms.reveal_part_replay_index, None)
        }
    };

    let replay_snapshot = app.session.gallery.replay.clone();
    let is_missing = selected_entry_missing(app, chain, frame) || replay_snapshot.as_ref().is_some_and(|r| r.missing);
    let baseline_only = replay_snapshot.as_ref().is_some_and(|r| r.baseline_only);
    let moment_count = replay_snapshot.as_ref().map_or(0, |r| r.moments.len());
    local.replay_step = local.replay_step.min(moment_count.saturating_sub(1));

    let now = ui.input(|input| input.time);
    let prev = local.replay_last_time.replace(now);
    let delta = match prev {
        Some(prev) if now.is_finite() && prev.is_finite() => (now - prev).clamp(0.0, 1.0),
        _ => 0.0,
    };
    if local.replay_playing
        && !is_missing
        && let Some(replay) = &replay_snapshot
        && replay.moments.len() > 1
    {
        let speed = if local.replay_speed.is_finite() { local.replay_speed.clamp(0.5, 4.0) } else { 1.0 };
        local.replay_accum_ms += delta * f64::from(speed) * 1000.0;
        let current_ms = replay.moments.get(local.replay_step).map_or(0, |m| m.elapsed_ms);
        let target_ms = current_ms as f64 + local.replay_accum_ms;
        let next_idx = replay.moments.partition_point(|m| m.elapsed_ms as f64 <= target_ms).saturating_sub(1);
        local.replay_step = next_idx;
        local.replay_accum_ms = target_ms - replay.moments.get(next_idx).map_or(0, |m| m.elapsed_ms) as f64;
        if next_idx.saturating_add(1) >= replay.moments.len() {
            local.replay_playing = false;
            local.replay_accum_ms = 0.0;
        } else {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(16));
        }
    } else {
        local.replay_accum_ms = 0.0;
        if is_missing || moment_count <= 1 {
            local.replay_playing = false;
        }
    }

    let requested_step = (!is_missing).then_some(local.replay_step);
    let key = (project_id, chain, frame, requested_step);
    if !app.session.gallery.busy() && local.replay_requested != Some(key) {
        run(app, "komaphone.gallery.render", json!({"chain": chain, "frame": frame, "step": requested_step, "creature": false}));
        local.replay_requested = Some(key);
    }

    ui.add_space(8.0);
    let avail_h = ui.available_height();
    let stage_h = if avail_h.is_finite() { (avail_h - 122.0).clamp(180.0, 640.0) } else { 380.0 };
    let (stage_rect, _) = ui.allocate_exact_size(vec2(ui.available_width().max(1.0), stage_h), Sense::hover());
    let painter = ui.painter_at(stage_rect);
    painter.rect(stage_rect, CornerRadius::same(CARD_RADIUS), tokens.card, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let inner = stage_rect.shrink(10.0);
    if inner.width() > 2.0 && inner.height() > 2.0 {
        painter.rect_filled(inner, CornerRadius::same(2), tokens.canvas);
    }

    if is_missing {
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(Layout::centered_and_justified(Direction::TopDown)), |ui| {
            ui.label(RichText::new("Missing submission · no drawing history").color(tokens.text_dim));
        });
    } else if let Some(handle) = preview_texture(app, ui.ctx()) {
        let size = handle.size_vec2();
        if size.x > 0.0 && size.y > 0.0 && size.is_finite() && inner.width() > 2.0 && inner.height() > 2.0 {
            let scale = (inner.width() / size.x).min(inner.height() / size.y).min(1.0);
            let art_rect = Rect::from_center_size(inner.center(), size * scale);
            painter.image(handle.id(), art_rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            painter.rect_stroke(art_rect, 0.0, Stroke::new(1.0, tokens.card_border), StrokeKind::Outside);
        }
    } else {
        ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(Layout::centered_and_justified(Direction::TopDown)), |ui| {
            ui.label(RichText::new("Rendering replay frame...").color(tokens.text_dim));
        });
    }

    ui.add_space(8.0);
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            let bar_w = ui.available_width().max(120.0);
            let can_play = !is_missing && moment_count > 1;
            let disabled_tip = if is_missing {
                "Missing submission — no drawing history"
            } else if replay_snapshot.is_none() {
                "Loading drawing history…"
            } else {
                "Only one captured step — nothing to play back"
            };
            let step_counter =
                if is_missing || moment_count == 0 { "—".to_owned() } else { format!("{}/{moment_count}", local.replay_step.saturating_add(1)) };
            let step_max = moment_count.saturating_sub(1);
            let mut play_clicked = false;
            let mut frame_changed = false;
            let mut step_changed = false;
            let mut frame_val = usize::from(frame);
            let mut step_val = local.replay_step;

            let mut draw_play = |ui: &mut Ui| {
                let play_resp = play_pause_button(ui, local.replay_playing, can_play, tokens).on_disabled_hover_text(disabled_tip);
                remember(ui, "reveal.replay.play", &play_resp);
                if play_resp.clicked() {
                    play_clicked = true;
                }
            };
            let mut draw_step = |ui: &mut Ui, w: f32| {
                let slider = labeled_scrub_slider(
                    ui,
                    tokens,
                    ScrubSliderSpec {
                        label: "Timelapse",
                        counter: &step_counter,
                        max_value: step_max,
                        enabled: can_play,
                        disabled_tip: Some(disabled_tip),
                        width: w,
                    },
                    &mut step_val,
                );
                remember(ui, "reveal.replay.step", &slider);
                if slider.changed() {
                    step_changed = true;
                }
            };

            if let Some(frames) = anim_frames {
                let total_frames = frames.max(1);
                let frame_max = usize::from(total_frames.saturating_sub(1));
                frame_val = frame_val.min(frame_max);
                let frame_counter = format!("{}/{total_frames}", frame_val.saturating_add(1));
                let mut draw_frame = |ui: &mut Ui, w: f32| {
                    let slider = labeled_scrub_slider(
                        ui,
                        tokens,
                        ScrubSliderSpec {
                            label: "Frame",
                            counter: &frame_counter,
                            max_value: frame_max,
                            enabled: total_frames > 1,
                            disabled_tip: Some("Only one frame"),
                            width: w,
                        },
                        &mut frame_val,
                    );
                    remember(ui, "reveal.replay.frame", &slider);
                    if slider.changed() {
                        frame_changed = true;
                    }
                };
                if bar_w >= 820.0 {
                    let slider_budget = (bar_w - 330.0).max(260.0);
                    let frame_w = (slider_budget * 0.42).clamp(140.0, 300.0);
                    let step_w = (slider_budget * 0.58).clamp(180.0, 420.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        draw_play(ui);
                        draw_frame(ui, frame_w);
                        draw_step(ui, step_w);
                        ui.add_space(4.0);
                        render_speed_chips(ui, &mut local.replay_speed, tokens);
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                        draw_play(ui);
                        ui.add_space(4.0);
                        render_speed_chips(ui, &mut local.replay_speed, tokens);
                    });
                    ui.add_space(4.0);
                    let gap = 10.0;
                    if bar_w >= 260.0 {
                        let col_w = ((bar_w - gap) * 0.5).floor().max(80.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            draw_frame(ui, col_w);
                            draw_step(ui, col_w);
                        });
                    } else {
                        draw_frame(ui, bar_w);
                        draw_step(ui, bar_w);
                    }
                }
            } else {
                forget_rect(ui.ctx(), "reveal.replay.frame");
                let step_w = (bar_w - 320.0).clamp(140.0, 420.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(10.0, 4.0);
                    draw_play(ui);
                    draw_step(ui, step_w);
                    render_speed_chips(ui, &mut local.replay_speed, tokens);
                });
            }

            if play_clicked {
                if !local.replay_playing && local.replay_step.saturating_add(1) >= moment_count {
                    local.replay_step = 0;
                }
                local.replay_playing = !local.replay_playing;
                local.replay_accum_ms = 0.0;
                local.replay_last_time = Some(ui.input(|input| input.time));
                if local.replay_playing {
                    ui.ctx().request_repaint();
                }
            }
            if frame_changed && let Some(frames) = anim_frames {
                app.ui.rooms.animation.frame = frame_val.min(usize::from(frames.saturating_sub(1)));
                app.ui.rooms.animation.pause();
                local.reset_replay_cursor();
                if app.session.gallery.available() {
                    app.session.gallery.replay = None;
                }
                ui.ctx().request_repaint();
            } else if step_changed {
                local.replay_step = step_val.min(step_max);
                local.replay_playing = false;
                local.replay_accum_ms = 0.0;
                ui.ctx().request_repaint();
            }
            ui.add_space(2.0);
            if is_missing {
                ui.label(RichText::new("Missing submission · no drawing history").small().color(tokens.text_dim));
            } else if baseline_only {
                ui.label(RichText::new("Current-state baseline · no earlier drawing history").small().color(tokens.text_dim));
            } else if let Some(moment) = replay_snapshot.as_ref().and_then(|r| r.moments.get(local.replay_step)) {
                ui.label(
                    RichText::new(format!(
                        "Step {} of {} · {:.2}s · {} · {}",
                        local.replay_step.saturating_add(1),
                        moment_count,
                        moment.elapsed_ms as f64 / 1000.0,
                        moment.kind,
                        moment.command
                    ))
                    .small()
                    .color(tokens.text_dim),
                );
            }
        });
}

fn render_notes_drawer(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, game: GameId, tokens: &Tokens) {
    if app.ui.rooms.requested_notes != Some((room.id, game, room.epoch)) && !app.session.rooms.busy() {
        run(app, "komaphone.reveal.notes", json!({}));
        app.ui.rooms.requested_notes = Some((room.id, game, room.epoch));
    }
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            egui::CollapsingHeader::new(RichText::new("Handoff notes").strong().size(13.0).color(tokens.text))
                .id_salt(("komaphone-reveal-notes", game.as_str(), app.ui.rooms.animation.chain))
                .default_open(true)
                .show(ui, |ui| {
                    let mut count = 0usize;
                    for (assignment, note) in &app.session.rooms.media.notes {
                        if assignment.chain == app.ui.rooms.animation.chain && !note.is_empty() {
                            ui.label(format!("Frame {}: {}", u16::from(assignment.round) + 1, note));
                            count = count.saturating_add(1);
                        }
                    }
                    if !app.session.rooms.media.notes_loaded(room.id, room.epoch) {
                        ui.label(RichText::new("Handoff notes have not loaded yet.").color(tokens.text_dim));
                        if ui.add_enabled(!app.session.rooms.busy(), egui::Button::new("Retry notes")).clicked() {
                            app.ui.rooms.requested_notes = None;
                        }
                    } else if count == 0 {
                        ui.label(RichText::new("No handoff notes for this chain.").color(tokens.text_dim));
                    }
                });
        });
}

fn render_bottom_bar(app: &mut PhotocraftApp, ui: &mut Ui, room: &RoomView, rect: Rect, tokens: &Tokens) {
    ui.painter().rect_filled(rect, 0.0, tokens.chrome);
    ui.painter().hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0, tokens.separator));

    let inner = rect.shrink2(vec2(12.0, 0.0));
    let is_moderator = app.session.rooms.status.profile.as_ref().is_some_and(|p| p.id == room.moderator);

    let left_end = ui
        .scope_builder(egui::UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if is_moderator {
                let next_enabled = app.session.is_enabled("komaphone.room.next");
                let play_again = primary_button(ui, "Play Again", next_enabled, tokens).on_hover_text("Return the room to the lobby for another round");
                remember(ui, "komaphone.room.next", &play_again);
                if play_again.clicked() {
                    run(app, "komaphone.room.next", json!({}));
                }

                let archive_enabled = app.session.is_enabled("komaphone.room.archive");
                let archive = secondary_button(ui, "Archive & Home", archive_enabled, tokens).on_hover_text("Archive this finished game and return to Home");
                remember(ui, "komaphone.room.archive", &archive);
                if archive.clicked() {
                    match app.run("komaphone.room.archive", json!({})) {
                        Ok(_) => {
                            app.ui.rooms.view_reveal = false;
                            app.ui.rooms.reveal_timelapse_active = false;
                            app.ui.rooms.reveal_pending_action = None;
                            app.ui.rooms.corpse_view.isolated_part = None;
                            open_home(app);
                        }
                        Err(error) => app.ui.status = error,
                    }
                }
            }
            ui.cursor().left()
        })
        .inner;

    let right_rect = Rect::from_min_max(pos2(left_end.min(inner.right()), inner.top()), inner.max);
    ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let return_local = secondary_button(ui, "Return to my local drawings", true, tokens).on_hover_text("Close reveal and return to your local drawings");
        remember(ui, "reveal.returnHome", &return_local);
        if return_local.clicked() {
            app.ui.rooms.view_reveal = false;
            app.ui.rooms.reveal_timelapse_active = false;
            app.ui.rooms.reveal_pending_action = None;
            app.ui.rooms.corpse_view.isolated_part = None;
        }

        let back_room = secondary_button(ui, "Back to Room", true, tokens).on_hover_text("Open the Party Game room view");
        remember(ui, "reveal.room", &back_room);
        if back_room.clicked() {
            app.ui.rooms.corpse_view.isolated_part = None;
            app.ui.rooms.open = true;
        }
    });
}

fn persist_reveal_position(app: &mut PhotocraftApp, ui: &Ui, room: &RoomView, game: GameId) {
    let (chain, frame) = match room.mode {
        Mode::Animation { .. } => (app.ui.rooms.animation.chain, app.ui.rooms.animation.frame as u8),
        Mode::ExquisiteCorpse => (app.ui.rooms.corpse_view.chain, 0),
    };
    let position = json!({
        "game": game,
        "chain": chain,
        "frame": frame,
        "fps": app.ui.rooms.animation.fps,
        "looping": app.ui.rooms.animation.looping,
        "visible_parts": app.ui.rooms.corpse_view.visible_parts
    });
    let saved = app.session.rooms.status.reveal_position.as_ref().and_then(|p| serde_json::to_value(p).ok());
    let now = ui.input(|input| input.time);
    let playback_due = matches!(room.mode, Mode::ExquisiteCorpse) || !app.ui.rooms.animation.playing || now - app.ui.rooms.last_reveal_save_time >= 1.0;
    if saved.as_ref() != Some(&position) && !app.session.rooms.busy() && playback_due {
        run(app, "komaphone.reveal.position", position);
        app.ui.rooms.last_reveal_save_time = now;
    }
}

fn render_notice_banner(ui: &mut Ui, message: &str, border: Color32, tokens: &Tokens) {
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            ui.label(RichText::new(message).size(12.0).color(tokens.text));
        });
}

fn primary_button(ui: &mut Ui, label: &str, enabled: bool, tokens: &Tokens) -> Response {
    let fill = if enabled { tokens.primary_bg } else { tokens.field };
    let border = if enabled { tokens.accent_border } else { tokens.field_border };
    let color = if enabled { tokens.primary_text } else { tokens.text_dim };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).strong().size(12.5).color(color))
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .min_size(vec2(0.0, 26.0)),
    )
}

fn secondary_button(ui: &mut Ui, label: &str, enabled: bool, tokens: &Tokens) -> Response {
    let color = if enabled { tokens.text } else { tokens.text_dim };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(12.5).color(color))
            .fill(tokens.field)
            .stroke(Stroke::new(1.0, tokens.field_border))
            .corner_radius(CornerRadius::same(CARD_RADIUS))
            .min_size(vec2(0.0, 26.0)),
    )
}

fn segmented_button(ui: &mut Ui, label: &str, active: bool, tokens: &Tokens) -> Response {
    let fill = if active { tokens.primary_bg } else { Color32::TRANSPARENT };
    let stroke = if active { Stroke::new(1.0, tokens.accent_border) } else { Stroke::NONE };
    let color = if active { tokens.primary_text } else { tokens.text };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(CHIP_RADIUS))
            .min_size(vec2(0.0, 24.0)),
    )
}

fn selectable_chip(ui: &mut Ui, label: &str, active: bool, tokens: &Tokens) -> Response {
    let fill = if active { tokens.primary_bg } else { tokens.field };
    let border = if active { tokens.accent_border } else { tokens.field_border };
    let color = if active { tokens.primary_text } else { tokens.text };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(color))
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(CHIP_RADIUS))
            .min_size(vec2(0.0, 24.0)),
    )
}

fn mode_pill(ui: &mut Ui, label: &str, tokens: &Tokens) {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(11.5), tokens.text_dim);
    let pad_x = 8.0;
    let size = vec2(pad_x * 2.0 + galley.size().x, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        p.galley(pos2(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5), galley, tokens.text_dim);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), label));
}

fn saved_emerald_badge(ui: &mut Ui, tokens: &Tokens) -> Response {
    let emerald = semantic_emerald(tokens);
    let galley = ui.painter().layout_no_wrap("Saved".into(), FontId::proportional(12.0), tokens.text);
    let pad_x = 9.0;
    let dot_d = 7.0;
    let gap = 5.0;
    let size = vec2(pad_x * 2.0 + dot_d + gap + galley.size().x, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(CARD_RADIUS), tokens.field, Stroke::new(1.0, emerald), StrokeKind::Inside);
        p.circle_filled(pos2(rect.left() + pad_x + dot_d * 0.5, rect.center().y), 3.2, emerald);
        p.galley(pos2(rect.left() + pad_x + dot_d + gap, rect.center().y - galley.size().y * 0.5), galley, tokens.text);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, false, "Saved"));
    resp
}

/// Font-safe Play/Pause button using painted vector triangle/bars instead of `U+25B6`.
fn play_pause_button(ui: &mut Ui, playing: bool, enabled: bool, tokens: &Tokens) -> Response {
    let label = if playing { "Pause" } else { "Play" };
    let ink = if !enabled { tokens.text_dim } else { tokens.primary_text };
    let fill = if !enabled { tokens.field } else { tokens.primary_bg };
    let border = if !enabled { tokens.field_border } else { tokens.accent_border };
    let galley = ui.painter().layout_no_wrap(label.into(), FontId::proportional(12.0), ink);
    let pad_x = 9.0;
    let icon_w = 8.0;
    let gap = 5.0;
    let size = vec2(pad_x * 2.0 + icon_w + gap + galley.size().x, 26.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(CARD_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let ix = rect.left() + pad_x;
        let cy = rect.center().y;
        if playing {
            p.rect_filled(Rect::from_min_size(pos2(ix + 1.0, cy - 4.0), vec2(2.2, 8.0)), 0.0, ink);
            p.rect_filled(Rect::from_min_size(pos2(ix + 4.8, cy - 4.0), vec2(2.2, 8.0)), 0.0, ink);
        } else {
            let tri = vec![pos2(ix + 1.0, cy - 4.2), pos2(ix + 7.5, cy), pos2(ix + 1.0, cy + 4.2)];
            p.add(egui::Shape::convex_polygon(tri, ink, Stroke::NONE));
        }
        p.galley(pos2(ix + icon_w + gap, cy - galley.size().y * 0.5), galley, ink);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::komaphone_workspace::control_rect;
    use crate::theme::ThemeKind;
    use egui::{Event, PointerButton, Vec2};
    use photocraft_engine::Session;
    use photocraft_engine::party::room::{Assignment, MemberView};
    use photocraft_engine::party::{AssignmentId, DeviceId, Participant, ParticipantId, RoomId};

    fn fixture_room(mode: Mode, phase: Phase) -> RoomView {
        let game = GameId::new(&"e".repeat(32)).unwrap();
        let rounds = mode.rounds(3).unwrap();
        let members: Vec<MemberView> = (0..3u8)
            .map(|i| MemberView {
                participant: Participant {
                    id: ParticipantId::new(&format!("{:032x}", i + 1)).unwrap(),
                    device: DeviceId::new(&format!("{:032x}", i + 11)).unwrap(),
                    display_name: format!("Player {}", i + 1),
                },
                connected: true,
                ready: true,
            })
            .collect();
        let reveal = (0..3u8)
            .flat_map(|chain| {
                let members = members.clone();
                (0..rounds).map(move |round| RevealedEntry::Missing {
                    assignment: Assignment {
                        id: AssignmentId { game, chain, round },
                        player: members[usize::from((chain + round) % 3)].participant.id,
                        project: ProjectId::new(&format!("{:032x}", 300 + u16::from(chain) * 16 + u16::from(round))).unwrap(),
                    },
                    reason: "Fixture".into(),
                })
            })
            .collect();
        RoomView {
            id: RoomId::new(&"f".repeat(32)).unwrap(),
            revision: 10,
            epoch: u64::from(rounds),
            phase,
            round: rounds.saturating_sub(1),
            mode,
            timer_ms: None,
            moderator: members[0].participant.id,
            members,
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment: None,
            reveal,
        }
    }

    fn fixture_app(mode: Mode) -> PhotocraftApp {
        let room = fixture_room(mode, Phase::Reveal);
        let mut app = PhotocraftApp::new(Session::new(), Default::default());
        app.ui.komaphone.enabled = true;
        app.custom_titlebar = true;
        app.ui.rooms.view_reveal = true;
        app.session.rooms.status.profile = Some(room.members[0].participant.clone());
        app.session.rooms.status.room = Some(room);
        app
    }

    fn run_frame(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, events: Vec<Event>) -> Vec<String> {
        let mut texts = Vec::new();
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), events, ..Default::default() }, |ui| {
            top_bar(app, ui);
            let t = Tokens::get(ui.ctx());
            egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas)).show(ui, |ui| {
                show(app, ui);
            });
        });
        for shape in &out.shapes {
            collect_text(&shape.shape, &mut texts);
        }
        out.textures_delta.clear();
        texts
    }

    fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(list) => {
                for item in list {
                    collect_text(item, out);
                }
            }
            _ => {}
        }
    }

    fn click(app: &mut PhotocraftApp, ctx: &egui::Context, size: Vec2, id: &str) -> Vec<String> {
        run_frame(app, ctx, size, vec![]);
        let rect = control_rect(ctx, id).unwrap_or_else(|| panic!("missing control `{id}`"));
        let pos = rect.center();
        run_frame(
            app,
            ctx,
            size,
            vec![Event::PointerMoved(pos), Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() }],
        );
        run_frame(app, ctx, size, vec![Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
        run_frame(app, ctx, size, vec![])
    }

    #[test]
    fn top_bar_and_show_fit_without_clipping_at_1280_and_1600() {
        for mode in [Mode::Animation { rotations: 2 }, Mode::ExquisiteCorpse] {
            for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0)] {
                let mut app = fixture_app(mode);
                let ctx = egui::Context::default();
                PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
                run_frame(&mut app, &ctx, size, vec![]);
                run_frame(&mut app, &ctx, size, vec![]);
                let viewport = Rect::from_min_size(Pos2::ZERO, size);

                let required: &[&str] = match mode {
                    Mode::Animation { .. } => &[
                        "reveal.home",
                        "komaphone.gallery.download",
                        "reveal.export",
                        "reveal.remix",
                        "reveal.openGallery",
                        "reveal.mode.animation",
                        "reveal.mode.timelapse",
                        "komaphone.animation.play",
                        "komaphone.animation.loop",
                        "komaphone.animation.speed",
                        "komaphone.animation.frame",
                        "komaphone.animation.notes",
                        "komaphone.room.next",
                        "komaphone.room.archive",
                        "reveal.room",
                        "reveal.returnHome",
                    ],
                    Mode::ExquisiteCorpse => &[
                        "reveal.home",
                        "komaphone.gallery.download",
                        "reveal.export",
                        "reveal.remix",
                        "reveal.openGallery",
                        "reveal.mode.creature",
                        "reveal.mode.partReplay",
                        "corpse.chain.0",
                        "corpse.reveal.head",
                        "corpse.reveal.torso",
                        "corpse.reveal.full",
                        "corpse.reveal.fit",
                        "corpse.reveal.zoomOut",
                        "corpse.reveal.zoomIn",
                        "komaphone.room.next",
                        "komaphone.room.archive",
                        "reveal.room",
                        "reveal.returnHome",
                    ],
                };
                for &id in required {
                    let rect = control_rect(&ctx, id).unwrap_or_else(|| panic!("missing `{id}` for {mode:?} at {size:?}"));
                    assert!(viewport.contains_rect(rect), "`{id}` clipped outside {viewport:?}: {rect:?}");
                    assert!(rect.width() > 4.0 && rect.height() > 4.0, "`{id}` collapsed: {rect:?}");
                }

                // Ensure top bar left (`reveal.home`) never overlaps top bar right (`komaphone.gallery.download`).
                let home_r = control_rect(&ctx, "reveal.home").unwrap();
                let save_r = control_rect(&ctx, "komaphone.gallery.download").unwrap();
                assert!(home_r.right() + 20.0 < save_r.left(), "top bar overlap at {size:?}: home={home_r:?}, save={save_r:?}");

                // Ensure bottom bar left and right groups never overlap.
                let archive_r = control_rect(&ctx, "komaphone.room.archive").unwrap();
                let room_r = control_rect(&ctx, "reveal.room").unwrap();
                assert!(archive_r.right() + 12.0 < room_r.left(), "bottom bar overlap at {size:?}: archive={archive_r:?}, room={room_r:?}");

                if mode == Mode::ExquisiteCorpse {
                    let full_r = control_rect(&ctx, "corpse.reveal.full").unwrap();
                    let fit_r = control_rect(&ctx, "corpse.reveal.fit").unwrap();
                    assert!(
                        full_r.right() + 4.0 <= fit_r.left() || full_r.bottom() <= fit_r.top(),
                        "corpse toolbar overlap at {size:?}: full={full_r:?}, fit={fit_r:?}"
                    );
                }

                forget_controls(&ctx);
                assert!(control_rect(&ctx, "reveal.home").is_none());
            }
        }
    }

    #[test]
    fn unavailable_gallery_timelapse_shows_honest_notice_without_panicking() {
        let size = vec2(1280.0, 720.0);
        for (mode, mode_btn) in [(Mode::Animation { rotations: 1 }, "reveal.mode.timelapse"), (Mode::ExquisiteCorpse, "reveal.mode.partReplay")] {
            let mut app = fixture_app(mode);
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            assert!(!app.session.gallery.available());

            let texts = click(&mut app, &ctx, size, mode_btn);
            assert!(app.ui.rooms.reveal_pending_action.is_none(), "pending action must clear when gallery is unavailable");
            assert!(!app.ui.rooms.reveal_timelapse_active);
            assert!(texts.iter().any(|t| t.contains(UNAVAILABLE_GALLERY_NOTICE)), "expected honest notice for {mode:?}, got {texts:?}");

            // Returning to primary reveal mode dismisses the notice cleanly.
            let back_btn = match mode {
                Mode::Animation { .. } => "reveal.mode.animation",
                Mode::ExquisiteCorpse => "reveal.mode.creature",
            };
            let after = click(&mut app, &ctx, size, back_btn);
            assert!(!after.iter().any(|t| t.contains(UNAVAILABLE_GALLERY_NOTICE)));
        }
    }

    #[test]
    fn saved_game_renders_emerald_badge_and_mode_switch_clears_on_return() {
        let size = vec2(1280.0, 720.0);
        let mut app = fixture_app(Mode::ExquisiteCorpse);
        let game = first_reveal_game(app.session.rooms.status.room.as_ref().unwrap()).unwrap();
        let entry_id = ProjectId::new(game.as_str()).unwrap();
        app.session.gallery.items.push(photocraft_engine::gallery::GalleryItem {
            id: entry_id,
            title: "Exquisite Corpse game".into(),
            kind: "creature".into(),
            authors: vec!["Player 1".into()],
            updated_at: "2026-12-16T00:00:00Z".into(),
            favorite: false,
            trashed: false,
            complete: true,
            draft: false,
            revision: 1,
            state: "Saved".into(),
            source_projects: vec![],
            saved_matches_head: false,
            has_saved_copy: false,
            has_unsaved_edits: false,
            untouched_blank: false,
            covered_by_game: false,
        });
        assert_eq!(find_saved_game(&app, game), Some(entry_id));

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let texts = run_frame(&mut app, &ctx, size, vec![]);
        assert!(texts.iter().any(|t| t == "Saved"), "expected Saved badge in top bar, got {texts:?}");
        assert!(!texts.iter().any(|t| t == "Save to Gallery"));

        click(&mut app, &ctx, size, "reveal.returnHome");
        assert!(!app.ui.rooms.view_reveal);
    }

    #[test]
    fn renders_cleanly_across_all_themes() {
        let size = vec2(1280.0, 720.0);
        for theme in ThemeKind::ALL {
            let mut app = fixture_app(Mode::Animation { rotations: 1 });
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, theme);
            run_frame(&mut app, &ctx, size, vec![]);
            assert!(control_rect(&ctx, "reveal.home").is_some(), "theme {theme:?}");
        }
    }

    #[test]
    fn prune_textures_keeps_gallery_preview_while_reveal_timelapse_is_active() {
        use photocraft_engine::party::gallery::GalleryManifest;
        use photocraft_engine::rooms::media::RoomImage;
        use std::sync::Arc;

        let mut app = fixture_app(Mode::ExquisiteCorpse);
        let room = app.session.rooms.status.room.clone().unwrap();
        let game = first_reveal_game(&room).unwrap();
        let entry_id = ProjectId::new(game.as_str()).unwrap();
        let actor = room.members[0].participant.id;
        let manifest = GalleryManifest::from_reveal(entry_id, &room, actor, "2026-12-16T00:00:00Z".into()).unwrap();
        app.session.gallery.active = Some(Arc::new(manifest));
        app.session.gallery.image = Some(Arc::new(RoomImage { width: 4, height: 4, rgba: vec![128; 64] }));
        app.session.gallery.image_revision = 1;
        app.ui.gallery.open = false;
        app.ui.rooms.reveal_timelapse_active = true;

        let ctx = egui::Context::default();
        let handle_before = preview_texture(&app, &ctx).expect("preview texture created");
        crate::komaphone_gallery::prune_textures(&app, &ctx);
        let handle_kept = preview_texture(&app, &ctx).expect("preview texture retained while timelapse active");
        assert_eq!(handle_before.id(), handle_kept.id(), "prune_textures must retain gallery-preview during reveal timelapse");

        app.ui.rooms.reveal_timelapse_active = false;
        crate::komaphone_gallery::prune_textures(&app, &ctx);
        let handle_reloaded = preview_texture(&app, &ctx).expect("preview texture recreated after prune");
        assert_ne!(handle_before.id(), handle_reloaded.id(), "prune_textures must release gallery-preview once timelapse closes");
    }

    #[test]
    fn reveal_timelapse_play_click_requests_immediate_repaint_without_jumping() {
        use photocraft_engine::gallery_media::{ReplayInfo, ReplayMoment};
        use photocraft_engine::party::gallery::GalleryManifest;
        use std::sync::Arc;

        let mut app = fixture_app(Mode::Animation { rotations: 1 });
        let room = app.session.rooms.status.room.clone().unwrap();
        let game = first_reveal_game(&room).unwrap();
        let entry_id = ProjectId::new(game.as_str()).unwrap();
        let actor = room.members[0].participant.id;
        let mut manifest = GalleryManifest::from_reveal(entry_id, &room, actor, "2026-12-16T00:00:00Z".into()).unwrap();
        if let GalleryContent::Game { room: ref mut r } = manifest.content {
            r.reveal.clear();
        }
        app.session.gallery.active = Some(Arc::new(manifest));
        app.session.gallery.replay = Some(ReplayInfo {
            duration_ms: 300,
            moments: (0..4).map(|i| ReplayMoment { revision: i + 1, elapsed_ms: i * 100, kind: "resolved".into(), command: "paint.stroke".into() }).collect(),
            baseline_only: false,
            missing: false,
        });
        let mut local = RevealLocalState::default();

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let size = vec2(1280.0, 720.0);
        let tokens = Tokens::for_kind(ThemeKind::Pro);
        let mut step = |time: f64, events: Vec<Event>| {
            let mut out =
                ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)), time: Some(time), events, ..Default::default() }, |ui| {
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
                        show_inline_replay(&mut app, ui, &room, entry_id, &mut local, &tokens);
                    });
                });
            out.textures_delta.clear();
            out
        };
        let _ = step(0.0, vec![]);
        let _ = step(0.05, vec![]);
        let play_pos = control_rect(&ctx, "reveal.replay.play").expect("reveal.replay.play").center();

        // Simulate sitting idle until t = 12.0s before clicking Play: must start playing at step 0 and request an immediate repaint.
        let _ = step(
            12.0,
            vec![
                Event::PointerMoved(play_pos),
                Event::PointerButton { pos: play_pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() },
            ],
        );
        let release = step(12.05, vec![Event::PointerButton { pos: play_pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
        assert!(local.replay_playing, "clicking Play must enable replay_playing (missing={})", selected_entry_missing(&app, 0, 0));
        assert_eq!(local.replay_step, 0, "clicking Play after idle pause must not skip past step 0");
        assert_eq!(local.replay_last_time, Some(12.05), "clicking Play must anchor replay_last_time to the click frame");
        let repaint_delay = release.viewport_output.get(&egui::ViewportId::ROOT).map(|v| v.repaint_delay);
        assert_eq!(repaint_delay, Some(std::time::Duration::ZERO), "clicking Play must schedule an immediate repaint");
    }

    #[test]
    fn reveal_timelapse_shows_side_by_side_frame_and_timelapse_sliders_and_scrubs() {
        use photocraft_engine::gallery_media::{ReplayInfo, ReplayMoment};
        use photocraft_engine::party::gallery::GalleryManifest;
        use std::sync::Arc;

        for size in [vec2(1280.0, 720.0), vec2(1600.0, 900.0), vec2(640.0, 720.0)] {
            let mut app = fixture_app(Mode::Animation { rotations: 2 });
            let room = app.session.rooms.status.room.clone().unwrap();
            let game = first_reveal_game(&room).unwrap();
            let entry_id = ProjectId::new(game.as_str()).unwrap();
            let actor = room.members[0].participant.id;
            let mut manifest = GalleryManifest::from_reveal(entry_id, &room, actor, "2026-12-16T00:00:00Z".into()).unwrap();
            if let GalleryContent::Game { room: ref mut r } = manifest.content {
                r.reveal.clear();
            }
            app.session.gallery.active = Some(Arc::new(manifest));
            app.session.gallery.replay = Some(ReplayInfo {
                duration_ms: 400,
                moments: (0..5)
                    .map(|i| ReplayMoment { revision: i + 1, elapsed_ms: i * 100, kind: "resolved".into(), command: "paint.stroke".into() })
                    .collect(),
                baseline_only: false,
                missing: false,
            });
            let mut local = RevealLocalState::default();
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
            let tokens = Tokens::for_kind(ThemeKind::Pro);
            let viewport = Rect::from_min_size(Pos2::ZERO, size);
            let step = |app: &mut PhotocraftApp, local: &mut RevealLocalState, time: f64, events: Vec<Event>| -> Vec<String> {
                let mut texts = Vec::new();
                let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(time), events, ..Default::default() }, |ui| {
                    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
                        show_inline_replay(app, ui, &room, entry_id, local, &tokens);
                    });
                });
                for shape in &out.shapes {
                    collect_text(&shape.shape, &mut texts);
                }
                out.textures_delta.clear();
                texts
            };
            let _ = step(&mut app, &mut local, 0.0, vec![]);
            let texts = step(&mut app, &mut local, 0.1, vec![]);
            assert!(texts.iter().any(|t| t == "Frame"));
            assert!(texts.iter().any(|t| t == "Timelapse"));
            assert!(texts.iter().any(|t| t == "1/6"));
            assert!(texts.iter().any(|t| t == "1/5"));

            let frame_r = control_rect(&ctx, "reveal.replay.frame").expect("reveal.replay.frame");
            let step_r = control_rect(&ctx, "reveal.replay.step").expect("reveal.replay.step");
            assert!(viewport.contains_rect(frame_r), "{size:?}: frame slider clipped {frame_r:?}");
            assert!(viewport.contains_rect(step_r), "{size:?}: step slider clipped {step_r:?}");
            assert!(frame_r.right() + 4.0 <= step_r.left(), "{size:?}: expected side-by-side frame/timelapse sliders: {frame_r:?} vs {step_r:?}");

            if size.x == 1280.0 {
                // Scrubbing Timelapse slider jumps replay_step and pauses playback.
                local.replay_playing = true;
                let target_step = pos2(step_r.right() - 2.0, step_r.center().y);
                let _ = step(
                    &mut app,
                    &mut local,
                    0.2,
                    vec![
                        Event::PointerMoved(target_step),
                        Event::PointerButton { pos: target_step, button: PointerButton::Primary, pressed: true, modifiers: Default::default() },
                    ],
                );
                let _ = step(
                    &mut app,
                    &mut local,
                    0.25,
                    vec![Event::PointerButton { pos: target_step, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }],
                );
                assert!(!local.replay_playing);
                assert!(local.replay_step > 0, "expected timelapse slider click to advance step");

                // Scrubbing Frame slider changes animation.frame and resets replay_step to 0.
                local.replay_playing = true;
                let target_frame = pos2(frame_r.right() - 2.0, frame_r.center().y);
                let _ = step(
                    &mut app,
                    &mut local,
                    0.3,
                    vec![
                        Event::PointerMoved(target_frame),
                        Event::PointerButton { pos: target_frame, button: PointerButton::Primary, pressed: true, modifiers: Default::default() },
                    ],
                );
                let _ = step(
                    &mut app,
                    &mut local,
                    0.35,
                    vec![Event::PointerButton { pos: target_frame, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }],
                );
                assert!(app.ui.rooms.animation.frame > 0, "expected frame slider click to advance frame");
                assert_eq!(local.replay_step, 0, "changing frame must reset replay_step");
                assert!(!local.replay_playing);

                // Single-moment replay disables Play and Timelapse slider without panicking.
                app.session.gallery.replay = Some(ReplayInfo {
                    duration_ms: 0,
                    moments: vec![ReplayMoment { revision: 1, elapsed_ms: 0, kind: "baseline".into(), command: "file.new".into() }],
                    baseline_only: true,
                    missing: false,
                });
                let single_texts = step(&mut app, &mut local, 0.4, vec![]);
                assert!(single_texts.iter().any(|t| t == "1/1"));
                let play_pos = control_rect(&ctx, "reveal.replay.play").unwrap().center();
                let _ = step(
                    &mut app,
                    &mut local,
                    0.5,
                    vec![
                        Event::PointerMoved(play_pos),
                        Event::PointerButton { pos: play_pos, button: PointerButton::Primary, pressed: true, modifiers: Default::default() },
                    ],
                );
                let _ = step(
                    &mut app,
                    &mut local,
                    0.55,
                    vec![Event::PointerButton { pos: play_pos, button: PointerButton::Primary, pressed: false, modifiers: Default::default() }],
                );
                assert!(!local.replay_playing, "single-moment replay must stay disabled");
            }
        }
    }
}
