//! Dedicated Canvas Gallery and Share & Members modals for Shared Canvases.
//!
//! All durable mutations route through the existing `komaphone.world.*` engine command seam.
//! Invite codes and tokens are masked on entry and never logged (`HIC-09`).
use super::{PhotocraftApp, Tokens, Value, button, folder_ui, folders::FolderView, json, panels, remember, run, scene};
use crate::komaphone_workspace::{forget_rect, forget_rects};
use egui::{Align, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, UiBuilder, pos2, vec2};
use panels::{CHIP_RADIUS, CONTROL_RADIUS, matte_danger_button, matte_primary_button, matte_primary_button_enabled, matte_secondary_button};

const MIN_CARD_WIDTH: f32 = 164.0;
const GRID_GAP: f32 = 10.0;
const CARD_HEIGHT: f32 = 150.0;
const GRID_VIRTUALIZE_ROW_THRESHOLD: usize = 6;
const MAX_INVITE_INPUT_CHARS: usize = 3072;

const GALLERY_UNIQUE_IDS: [&str; 7] = [
    "world.canvasGallery.close",
    "world.section.trash",
    "world.section.accept",
    "world.invitation",
    "world.invitation.reveal",
    "world.invitation.preview",
    "world.invitation.accept",
];

const SHARE_UNIQUE_IDS: [&str; 6] = [
    "world.shareModal.close",
    "world.section.people",
    "world.people.refresh",
    "world.invitation.copy",
    "world.invitation.copyCode",
    "world.invitation.copyLink",
];

const TRASH_CONFIRM_IDS: [&str; 2] = ["world.trashConfirm.confirm", "world.trashConfirm.cancel"];

fn accept_reveal_id() -> egui::Id {
    egui::Id::unique("world-accept-code-reveal")
}

fn modal_frame(tokens: &Tokens) -> egui::Frame {
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::same(16))
        .shadow(egui::Shadow { offset: [0, 8], blur: 24, spread: 0, color: tokens.shadow })
}

fn grid_columns(width: f32) -> usize {
    if !width.is_finite() || width <= MIN_CARD_WIDTH {
        return 1;
    }
    (((width + GRID_GAP) / (MIN_CARD_WIDTH + GRID_GAP)).floor() as usize).clamp(1, 4)
}

/// Clears tracked hit-rects for Canvas Gallery and Share & Members modals when leaving Shared Canvases.
pub(super) fn forget_modal_rects(ctx: &egui::Context) {
    forget_rects(ctx, GALLERY_UNIQUE_IDS);
    folder_ui::forget_folder_rects(ctx);
    forget_rects(ctx, SHARE_UNIQUE_IDS);
    forget_rects(ctx, TRASH_CONFIRM_IDS);
    forget_rects(
        ctx,
        [
            "world.return",
            "world.name",
            "world.section.restore",
            "world.disconnected.signIn",
            "world.peerLabels",
            "komaphone.world.create",
            "komaphone.world.list",
        ],
    );
    ctx.data_mut(|d| d.remove::<bool>(accept_reveal_id()));
}

/// Renders the Canvas Gallery modal or Share & Members modal when toggled open.
pub(super) fn show(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if !app.ui.world.canvas_gallery_open {
        forget_rects(ctx, GALLERY_UNIQUE_IDS);
        folder_ui::forget_folder_rects(ctx);
        if let Some(profile) = app.session.worlds.account.as_ref().map(|a| a.profile) {
            let folders = app.ui.world.folders.folders_for(profile);
            folder_ui::forget_folder_card_rects(ctx, folders);
            folder_ui::forget_folder_tab_rects(ctx, folders);
        }
        ctx.data_mut(|d| d.remove::<bool>(accept_reveal_id()));
    }
    if !app.ui.world.share_modal_open {
        forget_rects(ctx, SHARE_UNIQUE_IDS);
    }
    if app.ui.world.pending_trash.is_none() {
        forget_rects(ctx, TRASH_CONFIRM_IDS);
    }
    if app.ui.world.canvas_gallery_open {
        canvas_gallery_modal(app, ctx);
    } else if app.ui.world.share_modal_open {
        share_modal(app, ctx);
    }
    if let Some(pending) = app.ui.world.pending_trash.clone() {
        trash_confirm_modal(app, ctx, pending);
    }
}

fn trash_confirm_modal(app: &mut PhotocraftApp, ctx: &egui::Context, pending: super::PendingTrashCanvas) {
    let tokens = Tokens::get(ctx);
    let mut confirm = false;
    let mut cancel = false;
    let modal_resp = egui::Modal::new(egui::Id::unique("world-trash-confirm")).frame(modal_frame(&tokens)).backdrop_color(tokens.scrim).show(ctx, |ui| {
        ui.set_width((ctx.content_rect().width() - 64.0).clamp(260.0, 400.0));
        ui.spacing_mut().item_spacing.y = 10.0;
        ui.add(egui::Label::new(RichText::new("Move canvas to Trash?").font(crate::theme::semibold(15.0)).color(tokens.text)).selectable(false));
        let body = format!(
            "Move \"{}\" to Trash? Collaborators will lose access immediately. As owner, you can restore its artwork and previous member list from Trash later.",
            pending.name
        );
        ui.add(egui::Label::new(RichText::new(body).color(tokens.text_dim)).wrap().selectable(false));
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let can_delete = !app.ui.world.has_stranded_draft() && app.session.is_enabled("komaphone.world.delete");
                let confirm_btn = ui.add_enabled(can_delete, matte_danger_button(&tokens, "Move to Trash", can_delete).min_size(vec2(0.0, 26.0)));
                remember(ui, "world.trashConfirm.confirm", &confirm_btn);
                if confirm_btn.clicked() {
                    confirm = true;
                }
                let cancel_btn = ui.add(matte_secondary_button(&tokens, "Cancel").min_size(vec2(0.0, 26.0)));
                remember(ui, "world.trashConfirm.cancel", &cancel_btn);
                if cancel_btn.clicked() {
                    cancel = true;
                }
            });
        });
    });
    if modal_resp.should_close() || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        cancel = true;
    }
    if confirm && !app.ui.world.unfinished() {
        app.ui.world.last_deleted_name = Some(pending.name);
        app.ui.world.pending_trash = None;
        app.ui.world.canvas_gallery_open = false;
        run(app, "komaphone.world.delete", json!({ "canvas": pending.canvas, "expected_epoch": pending.expected_epoch }));
    } else if cancel {
        app.ui.world.pending_trash = None;
    }
}

#[derive(Default)]
struct GalleryHeaderActions {
    close: bool,
    open_solo: bool,
}

fn canvas_gallery_modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let tokens = Tokens::get(ctx);
    let content = ctx.content_rect();
    let modal_w = (content.width() - 48.0).clamp(280.0, 760.0);
    let max_body_h = (content.height() - 190.0).clamp(160.0, 540.0);
    let idle = !app.ui.world.has_stranded_draft();
    let popup_open_before = app.ui.world.popup_open_at_frame_start || egui::Popup::is_any_open(ctx);
    let mut actions = GalleryHeaderActions::default();

    // Ensure the active folder view still refers to an existing folder for the signed-in profile.
    if let Some(profile) = app.session.worlds.account.as_ref().map(|a| a.profile)
        && let FolderView::Folder(ref fid) = app.ui.world.folder_ui.view
        && app.ui.world.folders.folder_by_id(profile, fid).is_none()
    {
        app.ui.world.folder_ui.view = FolderView::Browse;
        app.ui.world.folder_ui.renaming = None;
        app.ui.world.folder_ui.pending_delete = None;
    }

    let modal_resp = egui::Modal::new(egui::Id::unique("world-canvas-gallery")).frame(modal_frame(&tokens)).backdrop_color(tokens.scrim).show(ctx, |ui| {
        ui.set_width((modal_w - 32.0).max(240.0));
        ui.spacing_mut().item_spacing.y = 8.0;

        gallery_header(ui, idle, &tokens, &mut actions);
        crate::widgets::hairline(ui);

        let Some(profile) = app.session.worlds.account.as_ref().map(|a| a.profile) else {
            folder_ui::forget_folder_rects(ui.ctx());
            disconnected_gallery_body(app, ui, &tokens, &mut actions.close);
            return;
        };

        create_canvas_row(app, ui, profile, idle, &tokens);
        folder_ui::inline_create_bar(app, ui, profile, &tokens);
        folder_ui::folder_nav_strip(app, ui, profile, &tokens);

        // `egui::Modal` centers its area, so `available_rect_before_wrap().height()` starts at half the viewport;
        // set `min_scrolled_height = max_body_h` while `auto_shrink([false, true])` still shrinks for short lists.
        egui::ScrollArea::vertical()
            .id_salt("world-canvas-gallery-scroll")
            .min_scrolled_height(max_body_h)
            .max_height(max_body_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                gallery_folder_body(app, ui, profile, idle, &tokens, &mut actions.close);
                ui.add_space(4.0);
                crate::widgets::hairline(ui);
                trash_section(app, ui, idle);
                let restore = egui::CollapsingHeader::new("Restore an archive")
                    .id_salt("world-gallery-restore")
                    .default_open(false)
                    .show(ui, |ui| panels::restore_archive(app, ui, idle));
                remember(ui, "world.section.restore", &restore.header_response);
                accept_invitation_section(app, ui, idle, &tokens);
            });
    });

    let blocked = app.ui.world.close_prompt || app.session.worlds.invite_preview.is_some() || app.ui.world.pending_trash.is_some();
    let popup_open_now = popup_open_before || egui::Popup::is_any_open(ctx);
    if !blocked && app.ui.world.folder_ui.has_active_inline_editor() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        app.ui.world.folder_ui.clear_inline_editors();
    } else if !blocked && !popup_open_now && (modal_resp.should_close() || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))) {
        actions.close = true;
    }

    if actions.open_solo && idle && !app.ui.world.unfinished() {
        app.ui.world.canvas_gallery_open = false;
        app.ui.world.folder_ui.clear_inline_editors();
        crate::komaphone_workspace::open_workroom(app);
    } else if actions.close {
        app.ui.world.canvas_gallery_open = false;
        app.ui.world.folder_ui.clear_inline_editors();
    }
}

fn gallery_header(ui: &mut egui::Ui, idle: bool, tokens: &Tokens, actions: &mut GalleryHeaderActions) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add(egui::Label::new(RichText::new("Shared Canvases").font(crate::theme::semibold(15.5)).color(tokens.text)).selectable(false));

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let close_resp = ui.add(matte_secondary_button(tokens, "Close").min_size(vec2(0.0, 24.0)));
            remember(ui, "world.canvasGallery.close", &close_resp);
            if close_resp.clicked() {
                actions.close = true;
            }
            let solo_resp = ui
                .add_enabled(idle, matte_secondary_button(tokens, "Solo Drawing").min_size(vec2(0.0, 24.0)))
                .on_hover_text("Return to Solo Drawing with open drawings");
            remember(ui, "world.return", &solo_resp);
            remember(ui, "workspace.workroom", &solo_resp);
            if solo_resp.clicked() {
                actions.open_solo = true;
            }
        });
    });
}

fn disconnected_gallery_body(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens, close_modal: &mut bool) {
    ui.add_space(6.0);
    ui.add(egui::Label::new(RichText::new("Sign in to browse or create shared canvases.").color(tokens.text_dim)).wrap().selectable(false));
    ui.add_space(6.0);
    let sign_in = ui.add(matte_primary_button(tokens, "Sign in with Google").min_size(vec2(0.0, 28.0)));
    remember(ui, "world.disconnected.signIn", &sign_in);
    if sign_in.clicked() {
        *close_modal = true;
        crate::komaphone_account::open_sign_in_gate(app, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases), None);
    }
}

fn create_canvas_row(app: &mut PhotocraftApp, ui: &mut egui::Ui, profile: scene::OwnerId, idle: bool, tokens: &Tokens) {
    let target_folder = match &app.ui.world.folder_ui.view {
        FolderView::Folder(fid) => app.ui.world.folders.folder_by_id(profile, fid).map(|f| (f.id.clone(), f.name.clone())),
        FolderView::Browse | FolderView::All => None,
    };
    let hint = match target_folder.as_ref() {
        Some((_, fname)) => format!("New canvas in {fname}"),
        None => "New canvas name".to_owned(),
    };
    let mut trigger_create = false;
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let refresh =
                ui.add_enabled(idle && app.session.is_enabled("komaphone.world.list"), matte_secondary_button(tokens, "Refresh").min_size(vec2(0.0, 24.0)));
            remember(ui, "komaphone.world.list", &refresh);
            if refresh.clicked() && !app.ui.world.unfinished() {
                run(app, "komaphone.world.list", json!({}));
            }

            folder_ui::new_folder_button(app, ui, idle, tokens);

            let create_tip = match target_folder.as_ref() {
                Some((_, fname)) => format!("Create a new shared canvas inside \"{fname}\""),
                None => "Create a new shared canvas".to_owned(),
            };
            let create = ui.add_enabled(idle, matte_primary_button_enabled(tokens, "Create canvas", idle).min_size(vec2(0.0, 24.0))).on_hover_text(create_tip);
            remember(ui, "komaphone.world.create", &create);
            if create.clicked() {
                trigger_create = true;
            }

            let field_w = ui.available_width().max(120.0);
            let input = ui.add(egui::TextEdit::singleline(&mut app.ui.world.name).desired_width(field_w).hint_text(hint));
            remember(ui, "world.name", &input);
            if idle && input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                trigger_create = true;
            }
        });
    });

    if trigger_create && idle {
        app.ui.world.message = None;
        super::clear_world_notice(app);
        super::layers_panel::flush_pending_layer_edits_now(app);
        match app.run("komaphone.world.create", json!({ "name": app.ui.world.name })) {
            Ok(out) => {
                let created = out.get("canvas").and_then(Value::as_str).and_then(|s| scene::CanvasId::new(s).ok());
                app.ui.world.pending_create_canvas = created;
                app.ui.world.folder_ui.pending_create_canvas_folder = created.zip(target_folder.map(|(fid, _)| fid)).map(|(cid, fid)| (profile, cid, fid));
            }
            Err(err) => app.ui.world.message = Some(err),
        }
    }
}

fn gallery_folder_body(app: &mut PhotocraftApp, ui: &mut egui::Ui, profile: scene::OwnerId, idle: bool, tokens: &Tokens, close_modal: &mut bool) {
    let folders = app.ui.world.folders.folders_for(profile).to_vec();
    if folders.is_empty() {
        folder_ui::forget_folder_header_rects(ui.ctx());
        let all_indices: Vec<usize> = (0..app.session.worlds.items.len()).collect();
        canvas_card_grid_for_indices(
            app,
            ui,
            profile,
            &all_indices,
            CardGridOptions { show_folder_badge: false, idle, show_global_empty: true },
            tokens,
            close_modal,
        );
        return;
    }

    match app.ui.world.folder_ui.view.clone() {
        FolderView::Browse => {
            folder_ui::forget_folder_header_rects(ui.ctx());
            ui.add(egui::Label::new(RichText::new("Folders").font(crate::theme::semibold(11.5)).color(tokens.text_dim)).selectable(false));
            folder_ui::folder_card_grid(app, ui, profile, idle, tokens);

            let unfiled_indices: Vec<usize> = app
                .session
                .worlds
                .items
                .iter()
                .enumerate()
                .filter_map(|(idx, item)| app.ui.world.folders.folder_id_for_canvas(profile, item.canvas).is_none().then_some(idx))
                .collect();

            forget_hidden_canvas_rects(ui.ctx(), app, &unfiled_indices);

            if !unfiled_indices.is_empty() {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Unfiled canvases ({})", unfiled_indices.len())).font(crate::theme::semibold(11.5)).color(tokens.text_dim),
                    )
                    .selectable(false),
                );
                canvas_card_grid_for_indices(
                    app,
                    ui,
                    profile,
                    &unfiled_indices,
                    CardGridOptions { show_folder_badge: false, idle, show_global_empty: false },
                    tokens,
                    close_modal,
                );
            } else if !app.session.worlds.items.is_empty() {
                ui.add_space(2.0);
                ui.add(egui::Label::new(RichText::new("All shared canvases are organized in folders.").size(11.5).color(tokens.text_dim)).selectable(false));
            } else {
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(RichText::new("Create a canvas above or open a folder to create one inside it.").size(11.5).color(tokens.text_dim))
                        .wrap()
                        .selectable(false),
                );
            }
        }
        FolderView::All => {
            folder_ui::forget_folder_header_rects(ui.ctx());
            folder_ui::forget_folder_card_rects(ui.ctx(), &folders);
            let all_indices: Vec<usize> = (0..app.session.worlds.items.len()).collect();
            canvas_card_grid_for_indices(
                app,
                ui,
                profile,
                &all_indices,
                CardGridOptions { show_folder_badge: true, idle, show_global_empty: true },
                tokens,
                close_modal,
            );
        }
        FolderView::Folder(fid) => {
            folder_ui::forget_folder_card_rects(ui.ctx(), &folders);
            let Some(folder) = folders.iter().find(|f| f.id == fid) else {
                app.ui.world.folder_ui.view = FolderView::Browse;
                return;
            };
            let folder_indices: Vec<usize> = app
                .session
                .worlds
                .items
                .iter()
                .enumerate()
                .filter_map(|(idx, item)| (app.ui.world.folders.folder_id_for_canvas(profile, item.canvas) == Some(fid.as_str())).then_some(idx))
                .collect();

            forget_hidden_canvas_rects(ui.ctx(), app, &folder_indices);
            folder_ui::active_folder_header(
                app,
                ui,
                profile,
                folder_ui::ActiveFolderInfo { id: &folder.id, name: &folder.name, canvas_count: folder_indices.len() },
                idle,
                tokens,
            );
            if folder_indices.is_empty() {
                folder_ui::empty_folder_card(app, ui, profile, &folder.id, &folder.name, idle, tokens);
            } else {
                forget_rect(ui.ctx(), "world.folder.emptyAdd");
                canvas_card_grid_for_indices(
                    app,
                    ui,
                    profile,
                    &folder_indices,
                    CardGridOptions { show_folder_badge: false, idle, show_global_empty: false },
                    tokens,
                    close_modal,
                );
            }
        }
    }
}

fn forget_hidden_canvas_rects(ctx: &egui::Context, app: &PhotocraftApp, visible_indices: &[usize]) {
    for (idx, item) in app.session.worlds.items.iter().enumerate() {
        if !visible_indices.contains(&idx) {
            let cid = item.canvas.as_str();
            forget_rect(ctx, &format!("world.open.{cid}"));
            forget_rect(ctx, &format!("world.thumbnail.{cid}"));
            forget_rect(ctx, &format!("world.card.folder.{cid}"));
        }
    }
}

struct CardSnapshot {
    canvas: scene::CanvasId,
    name: String,
    left_meta: String,
    status_token: String,
    sub_status: String,
    is_active: bool,
    currently_open: bool,
    folder_id: Option<String>,
    folder_name: Option<String>,
}

fn format_card_metadata(owner_label: &str, item_revision: u64, active_match: Option<(u64, usize)>) -> (String, String, String) {
    match active_match {
        Some((_, pending)) if pending > 0 => (owner_label.to_owned(), format!("{pending} pending"), format!("{owner_label} · {pending} waiting to sync")),
        Some((active_rev, _)) if item_revision > active_rev => {
            (owner_label.to_owned(), format!("rev {active_rev}->{item_revision}"), format!("{owner_label} · syncing ({active_rev} -> {item_revision})..."))
        }
        _ => (format!("{owner_label} · synced"), format!("rev {item_revision}"), format!("{owner_label} · synced (rev {item_revision})")),
    }
}

struct CardGridOptions {
    show_folder_badge: bool,
    idle: bool,
    show_global_empty: bool,
}

fn canvas_card_grid_for_indices(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    profile: scene::OwnerId,
    indices: &[usize],
    opts: CardGridOptions,
    tokens: &Tokens,
    close_modal: &mut bool,
) {
    let CardGridOptions { show_folder_badge, idle, show_global_empty } = opts;
    let total = indices.len();
    if total == 0 {
        if show_global_empty {
            egui::Frame::NONE
                .fill(tokens.field)
                .stroke(Stroke::new(1.0, tokens.card_border))
                .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0));
                    ui.add(
                        egui::Label::new(RichText::new("No shared canvases yet. Create one above or join by invite code below.").color(tokens.text_dim))
                            .wrap()
                            .selectable(false),
                    );
                });
        }
        return;
    }

    let grid_w = (ui.available_width() - 4.0).max(MIN_CARD_WIDTH);
    let cols = grid_columns(grid_w);
    let card_w = ((grid_w - GRID_GAP * (cols.saturating_sub(1) as f32)) / cols as f32).max(1.0);
    let row_count = total.div_ceil(cols);
    let stride = CARD_HEIGHT + GRID_GAP;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = GRID_GAP;
        let (first_row, last_row) = if row_count <= GRID_VIRTUALIZE_ROW_THRESHOLD {
            (0, row_count)
        } else {
            let top_y = ui.cursor().top();
            let clip = ui.clip_rect();
            if clip.top().is_finite() && clip.bottom().is_finite() && top_y.is_finite() {
                let start = (((clip.top() - top_y) / stride).floor().max(0.0) as usize).saturating_sub(1).min(row_count);
                let end = (((clip.bottom() - top_y) / stride).ceil().max(0.0) as usize).saturating_add(1).min(row_count);
                (start, end.clamp(start, start.saturating_add(24).min(row_count)))
            } else {
                (0, row_count.min(12))
            }
        };

        if first_row > 0 {
            ui.add_space(first_row as f32 * stride);
        }

        let start_idx = first_row.saturating_mul(cols);
        let end_idx = last_row.saturating_mul(cols).min(total);
        let visible_slice = indices.get(start_idx..end_idx).unwrap_or(&[]);
        let snapshots = snapshot_cards_by_indices(app, profile, visible_slice);

        for row in first_row..last_row {
            let (row_rect, _) = ui.allocate_exact_size(vec2(grid_w, CARD_HEIGHT), Sense::hover());
            let row_offset = row.saturating_sub(first_row).saturating_mul(cols);
            for col in 0..cols {
                let Some(snap) = snapshots.get(row_offset.saturating_add(col)) else {
                    break;
                };
                let x = row_rect.left() + (col as f32) * (card_w + GRID_GAP);
                let card_rect = Rect::from_min_size(pos2(x, row_rect.top()), vec2(card_w, CARD_HEIGHT));
                draw_canvas_card(app, ui, profile, CardDrawArgs { card_rect, snap, show_folder_badge, idle }, tokens, close_modal);
            }
        }

        let trailing_rows = row_count.saturating_sub(last_row);
        if trailing_rows > 0 {
            ui.add_space(trailing_rows as f32 * stride);
        }
    });
}

fn snapshot_cards_by_indices(app: &PhotocraftApp, profile: scene::OwnerId, indices: &[usize]) -> Vec<CardSnapshot> {
    let mut out = Vec::with_capacity(indices.len());
    let my_profile = app.session.worlds.account.as_ref().map(|a| a.profile);
    let active_info = app.session.worlds.active.as_ref().map(|a| (a.info.canvas, a.info.revision, a.pending));
    for &idx in indices {
        let Some(item) = app.session.worlds.items.get(idx) else {
            continue;
        };
        let owner_label = if my_profile == Some(item.owner) { "Owner: You".to_owned() } else { format!("Owner: {}", panels::display_name(app, item.owner)) };
        let active_match = active_info.filter(|(c, _, _)| *c == item.canvas);
        let (left_meta, status_token, sub_status) = format_card_metadata(&owner_label, item.revision, active_match.map(|(_, rev, pending)| (rev, pending)));
        let currently_open = active_match.is_some();
        let is_active = currently_open || app.ui.world.selected == Some(item.canvas);
        let folder = app.ui.world.folders.folder_for_canvas(profile, item.canvas);
        let folder_id = folder.map(|f| f.id.clone());
        let folder_name = folder.map(|f| f.name.clone());
        out.push(CardSnapshot {
            canvas: item.canvas,
            name: item.name.clone(),
            left_meta,
            status_token,
            sub_status,
            is_active,
            currently_open,
            folder_id,
            folder_name,
        });
    }
    out
}

struct CardDrawArgs<'a> {
    card_rect: Rect,
    snap: &'a CardSnapshot,
    show_folder_badge: bool,
    idle: bool,
}

fn draw_canvas_card(app: &mut PhotocraftApp, ui: &mut egui::Ui, profile: scene::OwnerId, args: CardDrawArgs<'_>, tokens: &Tokens, close_modal: &mut bool) {
    let CardDrawArgs { card_rect, snap, show_folder_badge, idle } = args;
    let sense = if idle { Sense::click() } else { Sense::hover() };
    let card_resp = ui.interact(card_rect, ui.scope_id().with(("world-gallery-card", snap.canvas.as_str())), sense);

    let fill = if snap.is_active {
        tokens.accent_soft
    } else if idle && card_resp.is_pointer_button_down_on() {
        tokens.pressed
    } else if idle && card_resp.hovered() {
        tokens.hover
    } else {
        tokens.field
    };
    let border = if snap.is_active {
        Stroke::new(1.5, tokens.accent)
    } else if idle && (card_resp.hovered() || card_resp.has_focus()) {
        Stroke::new(1.0, tokens.accent_border)
    } else {
        Stroke::new(1.0, tokens.card_border)
    };
    ui.painter().rect(card_rect, CornerRadius::same(CONTROL_RADIUS), fill, border, StrokeKind::Inside);

    let thumb_band = Rect::from_min_max(pos2(card_rect.left() + 6.0, card_rect.top() + 6.0), pos2(card_rect.right() - 6.0, card_rect.top() + 104.0));
    ui.painter().rect_filled(thumb_band, CornerRadius::same(CHIP_RADIUS), tokens.canvas);
    ui.painter().rect_stroke(thumb_band, CornerRadius::same(CHIP_RADIUS), Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    let inner_w = (thumb_band.width() - 4.0).max(16.0);
    let inner_h = (thumb_band.height() - 4.0).max(10.0);
    let scale = (inner_w / 160.0).min(inner_h / 100.0).min(1.0);
    let thumb_size = vec2((160.0 * scale).round(), (100.0 * scale).round());
    let thumb_rect = Rect::from_center_size(thumb_band.center(), thumb_size);
    let mut thumb_ui = ui.new_child(UiBuilder::new().max_rect(thumb_rect).layout(Layout::top_down(Align::Center)));
    thumb_ui.set_clip_rect(thumb_ui.clip_rect().intersect(thumb_band));
    super::thumbnails::show_sized(app, &mut thumb_ui, snap.canvas, thumb_size);
    ui.painter().rect_stroke(thumb_rect, CornerRadius::same(2), Stroke::new(1.0, tokens.card_border), StrokeKind::Outside);

    let folder_btn_busy = folder_ui::card_folder_controls(
        app,
        ui,
        profile,
        folder_ui::CardFolderOverlay {
            thumb_band,
            canvas: snap.canvas,
            current_folder_id: snap.folder_id.as_deref(),
            current_folder_name: snap.folder_name.as_deref(),
            show_badge: show_folder_badge,
            card_hovered: card_resp.hovered(),
            idle,
        },
        tokens,
    );

    let footer_rect = Rect::from_min_max(pos2(card_rect.left() + 8.0, thumb_band.bottom() + 6.0), pos2(card_rect.right() - 8.0, card_rect.bottom() - 6.0));
    let mut footer_ui = ui.new_child(UiBuilder::new().max_rect(footer_rect).layout(Layout::top_down(Align::Min)));
    footer_ui.set_clip_rect(footer_ui.clip_rect().intersect(footer_rect));
    footer_ui.spacing_mut().item_spacing.y = 2.0;
    let (title_color, meta_color) = if snap.is_active { tokens.accent_soft_text_pair(tokens.card) } else { (tokens.text, tokens.text_dim) };
    footer_ui.add(egui::Label::new(RichText::new(&snap.name).font(crate::theme::semibold(12.0)).color(title_color)).truncate().selectable(false));
    let meta_font = egui::FontId::proportional(10.5);
    let token_galley = footer_ui.painter().layout_no_wrap(snap.status_token.clone(), meta_font.clone(), meta_color);
    let token_w = token_galley.size().x;
    let row_w = footer_ui.available_width().max(1.0);
    let row_h = token_galley.size().y.max(13.0);
    let (meta_rect, _) = footer_ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
    let gap = 6.0;
    let owner_max_w = (meta_rect.width() - token_w - gap).max(0.0);
    if owner_max_w >= 12.0 {
        let owner_galley = crate::tab_strip::elided(&footer_ui, &snap.left_meta, meta_font, meta_color, owner_max_w);
        let owner_pos = pos2(meta_rect.left(), meta_rect.center().y - owner_galley.size().y * 0.5);
        footer_ui.painter().galley(owner_pos, owner_galley, meta_color);
    }
    let token_x = (meta_rect.right() - token_w).max(meta_rect.left());
    let token_pos = pos2(token_x, meta_rect.center().y - token_galley.size().y * 0.5);
    footer_ui.painter().galley(token_pos, token_galley, meta_color);

    let tip = match snap.folder_name.as_deref() {
        Some(fname) => format!("{}\nFolder: {}\n{}", snap.name, fname, snap.sub_status),
        None => format!("{}\n{}", snap.name, snap.sub_status),
    };
    card_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, idle, snap.is_active, &snap.name));
    let card_resp = card_resp.on_hover_text(tip);
    let card_resp = if idle { card_resp.on_hover_cursor(CursorIcon::PointingHand) } else { card_resp };
    remember(ui, &format!("world.open.{}", snap.canvas.as_str()), &card_resp);

    if idle {
        card_resp.context_menu(|ui| {
            folder_ui::card_folder_context_menu(app, ui, profile, snap.canvas, snap.folder_id.as_deref(), tokens);
        });
    }

    if idle && card_resp.clicked() && !folder_btn_busy && !app.ui.world.unfinished() {
        if !snap.currently_open {
            run(app, "komaphone.world.open", json!({ "canvas": snap.canvas }));
        }
        *close_modal = true;
    }
}

fn trash_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let trash_count = app.session.worlds.trash.len();
    let heading = if trash_count > 0 { format!("Trash ({trash_count})") } else { "Trash".to_owned() };
    let tokens = Tokens::get(ui.ctx());
    let active_owned = app.session.worlds.active.as_ref().and_then(|active| {
        let is_owner = app.session.worlds.account.as_ref().is_some_and(|a| a.profile == active.info.owner);
        is_owner.then_some((active.info.canvas, active.info.name.clone(), active.info.epoch))
    });
    let section = egui::CollapsingHeader::new(heading).id_salt("world-gallery-trash").default_open(false).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            button(app, ui, "Refresh Trash", "komaphone.world.trash", json!({}), idle);
            if let Some((canvas, name, epoch)) = active_owned {
                let delete_enabled = idle && app.session.is_enabled("komaphone.world.delete");
                let resp = ui.add_enabled(delete_enabled, matte_danger_button(&tokens, "Move active canvas to Trash", delete_enabled));
                remember(ui, "komaphone.world.delete", &resp);
                if resp.clicked() && !app.ui.world.unfinished() {
                    app.ui.world.pending_trash = Some(super::PendingTrashCanvas { canvas, name, expected_epoch: epoch });
                }
            }
        });
        ui.small("Only owners can restore deleted canvases. Restoration brings back their artwork and previous members.");
        if app.session.worlds.trash.is_empty() {
            ui.small("Trash is empty.");
            return;
        }
        panels::inline_rows(ui, 3, app.session.worlds.trash.len(), |ui, index| {
            let Some((canvas, name, epoch, deleted_at_ms)) =
                app.session.worlds.trash.get(index).map(|item| (item.canvas, item.name.clone(), item.owner_epoch, item.deleted_at_ms))
            else {
                return;
            };
            ui.horizontal_wrapped(|ui| {
                ui.add(egui::Label::new(RichText::new(&name).strong()).selectable(false));
                let deleted = crate::komaphone_time::format_unix_ms(deleted_at_ms);
                let time_resp = ui.small(format!("Deleted {}", deleted.display));
                if let Some(tooltip) = &deleted.tooltip {
                    time_resp.on_hover_text(tooltip);
                }
                let response = ui.add_enabled(idle, egui::Button::new("Restore canvas and members"));
                remember(ui, &format!("world.undelete.{}", canvas.as_str()), &response);
                if response.clicked() && !app.ui.world.unfinished() {
                    run(app, "komaphone.world.undelete", json!({ "canvas": canvas, "expected_epoch": epoch }));
                }
            });
        });
    });
    remember(ui, "world.section.trash", &section.header_response);
}

fn accept_invitation_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, tokens: &Tokens) {
    let section = egui::CollapsingHeader::new("Join by invite code").id_salt("world-gallery-accept").default_open(false).show(ui, |ui| {
        ui.add(egui::Label::new("Paste an invite code (ABCD-EFGH), komaphone:// link, or full JSON.").selectable(false));
        let reveal_key = accept_reveal_id();
        let mut revealed = ui.ctx().data(|d| d.get_temp::<bool>(reveal_key).unwrap_or(false));
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let toggle_label = if revealed { "Hide" } else { "Show" };
                let toggle = ui.add(matte_secondary_button(tokens, toggle_label).min_size(vec2(0.0, 22.0)));
                remember(ui, "world.invitation.reveal", &toggle);
                if toggle.clicked() {
                    revealed = !revealed;
                    ui.ctx().data_mut(|d| d.insert_temp(reveal_key, revealed));
                }
                let field_w = ui.available_width().max(120.0);
                let input = ui.add(
                    egui::TextEdit::singleline(&mut app.ui.world.accept_code)
                        .password(!revealed)
                        .char_limit(MAX_INVITE_INPUT_CHARS)
                        .desired_width(field_w)
                        .hint_text("ABCD-EFGH or komaphone://join/..."),
                );
                remember(ui, "world.invitation", &input);
            });
        });
        ui.horizontal(|ui| {
            let preview_btn = ui.add_enabled(idle, matte_secondary_button(tokens, "Preview"));
            remember(ui, "world.invitation.preview", &preview_btn);
            if preview_btn.clicked() && !app.ui.world.unfinished() {
                dispatch_preview_invite(app);
            }
            let accept_btn = ui.add_enabled(idle, matte_primary_button_enabled(tokens, "Accept", idle));
            remember(ui, "world.invitation.accept", &accept_btn);
            if accept_btn.clicked() && !app.ui.world.unfinished() {
                dispatch_accept_invite(app);
            }
        });
    });
    remember(ui, "world.section.accept", &section.header_response);
}

fn dispatch_preview_invite(app: &mut PhotocraftApp) {
    app.ui.world.message = None;
    let trimmed = app.ui.world.accept_code.trim().to_owned();
    if trimmed.is_empty() {
        app.ui.world.message = Some("Enter an invite code or komaphone:// link.".into());
    } else if trimmed.len() > MAX_INVITE_INPUT_CHARS {
        app.ui.world.message = Some("Invitation is too long".into());
    } else if crate::file_open::is_komaphone_uri(&trimmed) {
        match crate::file_open::parse_komaphone_join_uri(&trimmed) {
            Ok(join) => {
                app.ui.world.pending_invite_endpoint = join.endpoint;
                run(app, "komaphone.world.previewInvite", json!({ "code_or_token": join.code_or_token }));
            }
            Err(err) => app.ui.world.message = Some(err),
        }
    } else {
        run(app, "komaphone.world.previewInvite", json!({ "code_or_token": trimmed }));
    }
}

fn dispatch_accept_invite(app: &mut PhotocraftApp) {
    app.ui.world.message = None;
    let trimmed = app.ui.world.accept_code.trim().to_owned();
    if trimmed.is_empty() {
        app.ui.world.message = Some("Paste the complete invitation code.".into());
    } else if trimmed.len() > MAX_INVITE_INPUT_CHARS {
        app.ui.world.message = Some("Invitation is too long".into());
    } else if trimmed.starts_with('{') {
        match serde_json::from_str::<Value>(&trimmed) {
            Ok(value) => {
                run(app, "komaphone.world.accept", value);
            }
            Err(_) => app.ui.world.message = Some("Paste the complete invitation code.".into()),
        }
    } else if crate::file_open::is_komaphone_uri(&trimmed) {
        match crate::file_open::parse_komaphone_join_uri(&trimmed) {
            Ok(join) => {
                app.ui.world.pending_invite_endpoint = join.endpoint;
                run(app, "komaphone.world.previewInvite", json!({ "code_or_token": join.code_or_token }));
            }
            Err(err) => app.ui.world.message = Some(err),
        }
    } else {
        run(app, "komaphone.world.previewInvite", json!({ "code_or_token": trimmed }));
    }
}

fn share_modal(app: &mut PhotocraftApp, ctx: &egui::Context) {
    let Some((canvas_name, owner)) = app.session.worlds.active.as_ref().filter(|_| app.session.worlds.connected()).map(|active| {
        let is_owner = app.session.worlds.account.as_ref().is_some_and(|a| a.profile == active.info.owner);
        (active.info.name.clone(), is_owner)
    }) else {
        app.ui.world.share_modal_open = false;
        forget_rects(ctx, SHARE_UNIQUE_IDS);
        return;
    };

    let tokens = Tokens::get(ctx);
    let content = ctx.content_rect();
    let modal_w = (content.width() - 48.0).clamp(280.0, 520.0);
    let idle = !app.ui.world.has_stranded_draft();
    let mut close_modal = false;

    let modal_resp = egui::Modal::new(egui::Id::unique("world-share-modal")).frame(modal_frame(&tokens)).backdrop_color(tokens.scrim).show(ctx, |ui| {
        ui.set_width((modal_w - 32.0).max(240.0));
        ui.spacing_mut().item_spacing.y = 8.0;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let close_resp = ui.add(matte_secondary_button(&tokens, "Close").min_size(vec2(0.0, 24.0)));
                remember(ui, "world.shareModal.close", &close_resp);
                if close_resp.clicked() {
                    close_modal = true;
                }
                let remaining = ui.available_width().max(40.0);
                ui.allocate_ui_with_layout(vec2(remaining, 24.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add(egui::Label::new(RichText::new("Share & Members").font(crate::theme::semibold(15.5)).color(tokens.text)).selectable(false));
                    ui.add(egui::Label::new(RichText::new(&canvas_name).size(12.5).color(tokens.text_dim)).truncate().selectable(false))
                        .on_hover_text(&canvas_name);
                });
            });
        });

        crate::widgets::hairline(ui);

        let labels_resp = ui
            .checkbox(&mut app.ui.world.show_peer_labels, "Collaborator names")
            .on_hover_text("Show or hide name labels above collaborator cursors and live previews (local view only)");
        remember(ui, "world.peerLabels", &labels_resp);

        crate::widgets::hairline(ui);
        panels::invitations_section(app, ui, idle, owner);
        crate::widgets::hairline(ui);
        panels::members_section(app, ui, idle, owner);
    });

    let blocked = app.ui.world.close_prompt || app.session.worlds.invite_preview.is_some() || app.ui.world.pending_trash.is_some();
    if !blocked && (modal_resp.should_close() || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))) {
        close_modal = true;
    }
    if close_modal {
        app.ui.world.share_modal_open = false;
    }
}

#[cfg(test)]
mod tests {
    use super::{grid_columns, show};
    use crate::PhotocraftApp;
    use egui::{Event, Key, Modifiers, Pos2, RawInput, Rect, vec2};
    use photocraft_engine::{
        scene,
        worlds::{Account, Canvas, Viewer},
    };
    use std::sync::Arc;

    fn test_account() -> (scene::OwnerId, Account) {
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let account = Account { endpoint: "http://127.0.0.1:41234".into(), profile: owner, device: scene::shared::DeviceId::new(&"2".repeat(32)).unwrap() };
        (owner, account)
    }

    fn summary(tag: &str, owner: scene::OwnerId, name: &str) -> scene::world_protocol::CanvasSummary {
        scene::world_protocol::CanvasSummary {
            canvas: scene::CanvasId::new(&tag.repeat(32)).unwrap(),
            owner,
            name: name.into(),
            initial_name: name.into(),
            revision: 3,
            epoch: 1,
            updated_ms: 0,
            import_origin: None,
        }
    }

    #[test]
    fn gallery_grid_columns_and_modals_dismiss_on_escape() {
        assert_eq!(grid_columns(724.0), 4);
        assert_eq!(grid_columns(560.0), 3);
        assert_eq!(grid_columns(360.0), 2);
        assert_eq!(grid_columns(200.0), 1);
        assert_eq!(grid_columns(0.0), 1);
        assert_eq!(grid_columns(f32::NAN), 1);

        let (owner, account) = test_account();
        let first = summary("a", owner, "Studio Mural");
        let second = summary("b", owner, "Weekend Sketchbook");
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(account);
        app.session.worlds.items = vec![first.clone(), second.clone()];
        app.ui.world.open = true;
        app.ui.world.canvas_gallery_open = true;

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        for _ in 0..2 {
            ctx.run_ui(RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| show(&mut app, ui.ctx())).textures_delta.clear();
        }
        let r1 = crate::komaphone_workspace::control_rect(&ctx, &format!("world.open.{}", first.canvas.as_str())).unwrap();
        let r2 = crate::komaphone_workspace::control_rect(&ctx, &format!("world.open.{}", second.canvas.as_str())).unwrap();
        assert!(!r1.intersects(r2), "gallery cards must not overlap: {r1:?} vs {r2:?}");
        let t1 = crate::komaphone_workspace::control_rect(&ctx, &format!("world.thumbnail.{}", first.canvas.as_str())).unwrap();
        assert!((144.0..=160.0).contains(&t1.width()) && (90.0..=100.0).contains(&t1.height()), "expected 16:10 modal thumbnail without upscaling: {t1:?}");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.canvasGallery.close").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.section.restore").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.section.trash").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.section.accept").is_some());

        ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: vec![Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }],
                ..Default::default()
            },
            |ui| show(&mut app, ui.ctx()),
        )
        .textures_delta
        .clear();
        assert!(!app.ui.world.canvas_gallery_open);

        let world = Arc::new(scene::shared::WorldState::new(first.canvas, owner, first.name.clone()).unwrap());
        let first_canvas = first.canvas;
        app.session.worlds.active = Some(Canvas {
            info: first,
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(first_canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            notice: None,
        });
        app.ui.world.share_modal_open = true;
        for _ in 0..2 {
            ctx.run_ui(RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| show(&mut app, ui.ctx())).textures_delta.clear();
        }
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.shareModal.close").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.peerLabels").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.people.refresh").is_some());

        ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: vec![Event::Key { key: Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }],
                ..Default::default()
            },
            |ui| show(&mut app, ui.ctx()),
        )
        .textures_delta
        .clear();
        assert!(!app.ui.world.share_modal_open);
    }

    #[test]
    fn ew23_14_card_footer_right_aligns_non_truncated_revision_token() {
        assert_eq!(grid_columns(724.0), 4, "4-column layout width must stay unchanged");
        let (left_a, tok_a, tip_a) = super::format_card_metadata("Owner: VeryLongCollaboratorName", 15264, None);
        assert_eq!(left_a, "Owner: VeryLongCollaboratorName · synced");
        assert_eq!(tok_a, "rev 15264");
        assert_eq!(tip_a, "Owner: VeryLongCollaboratorName · synced (rev 15264)");
        let (left_b, tok_b, tip_b) = super::format_card_metadata("Owner: You", 11681, None);
        assert_eq!(left_b, "Owner: You · synced");
        assert_eq!(tok_b, "rev 11681");
        assert_eq!(tip_b, "Owner: You · synced (rev 11681)");

        let (owner, account) = test_account();
        let mut c1 = summary("c", owner, "Big Mural Alpha");
        c1.revision = 15264;
        let mut c2 = summary("d", owner, "Sketchbook Beta");
        c2.revision = 11681;
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(account);
        app.session.worlds.items = vec![c1.clone(), c2.clone()];
        app.ui.world.open = true;
        app.ui.world.canvas_gallery_open = true;

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        let mut last_out = None;
        for _ in 0..2 {
            let mut out = ctx.run_ui(RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| show(&mut app, ui.ctx()));
            out.textures_delta.clear();
            last_out = Some(out);
        }
        let out = last_out.expect("modal rendered");

        // Verify both 5-digit revision tokens render verbatim and unclipped inside the 154 px card footers.
        let mut found_15264 = false;
        let mut found_11681 = false;
        fn scan(clip: Rect, shape: &egui::Shape, f1: &mut bool, f2: &mut bool) {
            match shape {
                egui::Shape::Text(t) => {
                    let txt = t.galley.text();
                    let r = Rect::from_min_size(t.pos, t.galley.size());
                    if txt == "rev 15264" && r.left() >= clip.left() - 1.0 && r.right() <= clip.right() + 1.0 {
                        *f1 = true;
                    }
                    if txt == "rev 11681" && r.left() >= clip.left() - 1.0 && r.right() <= clip.right() + 1.0 {
                        *f2 = true;
                    }
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| scan(clip, s, f1, f2)),
                _ => {}
            }
        }
        for cs in &out.shapes {
            scan(cs.clip_rect, &cs.shape, &mut found_15264, &mut found_11681);
        }
        assert!(found_15264, "card footer must render 'rev 15264' unclipped inside ~154 px footer");
        assert!(found_11681, "card footer must render 'rev 11681' unclipped inside ~154 px footer");

        // Thumbnail dimensions and 4-column card layout remain unchanged.
        let t1 = crate::komaphone_workspace::control_rect(&ctx, &format!("world.thumbnail.{}", c1.canvas.as_str())).unwrap();
        assert!((144.0..=160.0).contains(&t1.width()) && (90.0..=100.0).contains(&t1.height()));
    }

    #[test]
    fn pending_create_inside_folder_auto_files_on_confirm_and_clears_on_error() {
        let (owner, account) = test_account();
        let created = summary("e", owner, "Dungeon Level 2");
        let failed = summary("f", owner, "Failed Board");
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(account);
        super::super::sync_account_transition(&mut app);
        let dnd = app.ui.world.folders.create_folder(owner, "D&D Maps").unwrap();

        // Confirm case: newly created canvas lands in D&D Maps automatically.
        app.ui.world.pending_create_canvas = Some(created.canvas);
        app.ui.world.folder_ui.pending_create_canvas_folder = Some((owner, created.canvas, dnd.id.clone()));
        app.session.worlds.items.push(created.clone());
        super::super::sync_pending_state(&mut app);
        assert!(app.ui.world.pending_create_canvas.is_none());
        assert!(app.ui.world.folder_ui.pending_create_canvas_folder.is_none());
        assert_eq!(app.ui.world.folders.folder_id_for_canvas(owner, created.canvas), Some(dnd.id.as_str()));

        // Error case: failed creation clears pending state and never leaves a stray assignment.
        app.ui.world.pending_create_canvas = Some(failed.canvas);
        app.ui.world.folder_ui.pending_create_canvas_folder = Some((owner, failed.canvas, dnd.id.clone()));
        app.session.worlds.error = Some("network failed".into());
        super::super::sync_pending_state(&mut app);
        assert!(app.ui.world.pending_create_canvas.is_none());
        assert!(app.ui.world.folder_ui.pending_create_canvas_folder.is_none());
        assert_eq!(app.ui.world.folders.folder_id_for_canvas(owner, failed.canvas), None);
    }
}
