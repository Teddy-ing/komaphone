//! Shared Canvas Gallery folder controls: inline creator, navigation pills,
//! 2×2 mini-thumbnail folder cards, folder header (add/rename/delete), and per-card move menus.
//!
//! Styled in Krita 5's matte neutral desktop grammar via [`Tokens`]: flat surfaces,
//! `1 px` crisp borders, `3–4 px` corners, and accessible contrast across all 14 themes.

use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Key, Layout, Margin, Popup, PopupCloseBehavior, Rect, RectAlign, Response, RichText,
    Sense, Stroke, StrokeKind, Ui, UiBuilder, pos2, vec2,
};

use super::folders::{FolderMembershipSummary, FolderView, MAX_FOLDER_NAME_CHARS, WorldFolder};
use super::panels::{CHIP_RADIUS, CONTROL_RADIUS, matte_danger_button, matte_primary_button_enabled, matte_secondary_button};
use super::{CanvasId, PhotocraftApp, Tokens, remember, scene};
use crate::icons;
use crate::komaphone_workspace::{forget_rect, forget_rects};

const MIN_CARD_WIDTH: f32 = 164.0;
const GRID_GAP: f32 = 10.0;
const CARD_HEIGHT: f32 = 150.0;
const FOLDER_GRID_VIRTUALIZE_ROW_THRESHOLD: usize = 6;
const FOLDER_NAV_WRAP_MAX: usize = 12;
const POPUP_ROW_HEIGHT: f32 = 24.0;

pub(super) const STATIC_FOLDER_IDS: [&str; 15] = [
    "world.folders.new",
    "world.folders.createInput",
    "world.folders.createConfirm",
    "world.folders.createCancel",
    "world.folder.tab.browse",
    "world.folder.tab.all",
    "world.folder.back",
    "world.folder.addCanvases",
    "world.folder.emptyAdd",
    "world.folder.rename",
    "world.folder.renameInput",
    "world.folder.renameSave",
    "world.folder.renameCancel",
    "world.folder.delete",
    "world.folder.deleteConfirm",
];

pub(super) const EXTRA_STATIC_FOLDER_IDS: [&str; 1] = ["world.folder.deleteCancel"];

pub(super) fn forget_folder_rects(ctx: &egui::Context) {
    forget_rects(ctx, STATIC_FOLDER_IDS);
    forget_rects(ctx, EXTRA_STATIC_FOLDER_IDS);
}

/// Metadata for the currently open folder header bar.
pub(super) struct ActiveFolderInfo<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub canvas_count: usize,
}

/// Overlay state for a single canvas card's folder badge and move/copy menu button.
pub(super) struct CardFolderOverlay<'a> {
    pub thumb_band: Rect,
    pub canvas: CanvasId,
    pub canvas_name: &'a str,
    pub current_folder_id: Option<&'a str>,
    pub current_folder_name: Option<&'a str>,
    pub show_badge: bool,
    pub card_hovered: bool,
    pub idle: bool,
}

pub(super) fn forget_folder_card_rects(ctx: &egui::Context, folders: &[WorldFolder]) {
    for folder in folders {
        crate::komaphone_workspace::forget_rect(ctx, &format!("world.folder.card.{}", folder.id));
        crate::komaphone_workspace::forget_rect(ctx, &format!("world.folder.menu.{}", folder.id));
    }
}

pub(super) fn forget_folder_tab_rects(ctx: &egui::Context, folders: &[WorldFolder]) {
    for folder in folders {
        crate::komaphone_workspace::forget_rect(ctx, &format!("world.folder.tab.{}", folder.id));
    }
}

pub(super) fn forget_folder_header_rects(ctx: &egui::Context) {
    forget_rects(
        ctx,
        [
            "world.folder.back",
            "world.folder.addCanvases",
            "world.folder.emptyAdd",
            "world.folder.rename",
            "world.folder.renameInput",
            "world.folder.renameSave",
            "world.folder.renameCancel",
            "world.folder.delete",
            "world.folder.deleteConfirm",
            "world.folder.deleteCancel",
        ],
    );
}

fn popup_frame(ui: &Ui, margin: Margin, tokens: &Tokens) -> Frame {
    Frame::popup(ui.style())
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(margin)
}

fn live_canvas_ids(app: &PhotocraftApp) -> Vec<CanvasId> {
    app.session.worlds.items.iter().map(|item| item.canvas).collect()
}

fn canvas_display_name(app: &PhotocraftApp, canvas: CanvasId) -> String {
    app.session.worlds.items.iter().find(|item| item.canvas == canvas).map_or_else(|| "canvas".to_owned(), |item| item.name.clone())
}

fn count_label(count: usize) -> String {
    match count {
        0 => "Empty".to_owned(),
        1 => "1 canvas".to_owned(),
        n => format!("{n} canvases"),
    }
}

/// Compact `New folder` button placed beside `Create canvas` and `Refresh`.
pub(super) fn new_folder_button(app: &mut PhotocraftApp, ui: &mut Ui, idle: bool, tokens: &Tokens) {
    let creating = app.ui.world.folder_ui.creating;
    let label = "New folder";
    let font = FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let icon_w = 13.0_f32;
    let gap = 5.0_f32;
    let pad_x = 8.0_f32;
    let width = pad_x * 2.0 + icon_w + gap + galley.size().x;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 24.0), if idle { Sense::click() } else { Sense::hover() });

    if ui.is_rect_visible(rect) {
        let (fill, border, fg, icon_tint) = if !idle {
            (tokens.field, Stroke::new(1.0, tokens.field_border), tokens.text_dim, tokens.text_dim)
        } else if creating {
            let (accent_fg, _) = tokens.accent_soft_text_pair(tokens.card);
            (tokens.accent_soft, Stroke::new(1.0, tokens.accent), accent_fg, accent_fg)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, Stroke::new(1.0, tokens.accent_border), tokens.text, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, Stroke::new(1.0, tokens.accent_border), tokens.text, tokens.text)
        } else {
            (tokens.field, Stroke::new(1.0, tokens.field_border), tokens.text, tokens.icon)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, border, StrokeKind::Inside);
        let icon_rect = Rect::from_min_size(pos2(rect.left() + pad_x, rect.center().y - icon_w * 0.5), vec2(icon_w, icon_w));
        icons::paint(ui, icon_rect, "folder-plus", icon_w, icon_tint);
        let text_galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(12.0), fg);
        let text_pos = pos2(icon_rect.right() + gap, rect.center().y - text_galley.size().y * 0.5);
        ui.painter().galley(text_pos, text_galley, fg);
    }

    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, idle, creating, label));
    let tip = if creating {
        "Close new folder input"
    } else if app.session.worlds.is_local() {
        "Create a folder to organize your local canvases"
    } else {
        "Create a folder to organize your shared canvases"
    };
    let resp = resp.on_hover_text(tip);
    let resp = if idle { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    remember(ui, "world.folders.new", &resp);
    if idle && resp.clicked() {
        if creating {
            app.ui.world.folder_ui.clear_inline_editors();
        } else {
            app.ui.world.folder_ui.begin_create(None);
        }
    }
}

/// Inline create-folder bar shown right beneath the Create Canvas row when active.
pub(super) fn inline_create_bar(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, tokens: &Tokens) {
    if !app.ui.world.folder_ui.creating {
        forget_rects(ui.ctx(), ["world.folders.createInput", "world.folders.createConfirm", "world.folders.createCancel"]);
        return;
    }

    let assign_target = app.ui.world.folder_ui.create_and_assign;
    let copy_target = app.ui.world.folder_ui.create_local_for_copy.clone();
    let subtitle = if let Some((_, ref name)) = copy_target {
        Some(format!("New local folder for copy of \"{name}\""))
    } else {
        assign_target.map(|cid| format!("New folder for \"{}\"", canvas_display_name(app, cid)))
    };
    let mut submit = false;
    let mut cancel = false;

    Frame::NONE
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.accent_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            ui.spacing_mut().item_spacing.y = 5.0;
            if let Some(ref line) = subtitle {
                ui.add(egui::Label::new(RichText::new(line).size(11.0).color(tokens.accessible_meta_on(tokens.field))).truncate().selectable(false));
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (icon_rect, _) = ui.allocate_exact_size(vec2(16.0, 22.0), Sense::hover());
                icons::paint(ui, icon_rect, "folder-plus", 14.0, tokens.accent);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let cancel_resp = ui.add(matte_secondary_button(tokens, "Cancel").min_size(vec2(0.0, 24.0)));
                    remember(ui, "world.folders.createCancel", &cancel_resp);
                    if cancel_resp.clicked() {
                        cancel = true;
                    }
                    let can_submit = !app.ui.world.folder_ui.create_input.trim().is_empty();
                    let confirm_label = if copy_target.is_some() { "Create & Copy" } else { "Create" };
                    let create_resp = ui.add_enabled(can_submit, matte_primary_button_enabled(tokens, confirm_label, can_submit).min_size(vec2(0.0, 24.0)));
                    remember(ui, "world.folders.createConfirm", &create_resp);
                    if create_resp.clicked() {
                        submit = true;
                    }
                    let field_w = ui.available_width().max(120.0);
                    let hint = if copy_target.is_some() { "Local folder name (e.g. Backups, Comics)" } else { "Folder name (e.g. Comics, D&D Maps)" };
                    let input_resp = ui.add(
                        egui::TextEdit::singleline(&mut app.ui.world.folder_ui.create_input)
                            .char_limit(MAX_FOLDER_NAME_CHARS)
                            .desired_width(field_w)
                            .hint_text(hint),
                    );
                    remember(ui, "world.folders.createInput", &input_resp);
                    if app.ui.world.folder_ui.create_focus_requested {
                        input_resp.request_focus();
                        app.ui.world.folder_ui.create_focus_requested = false;
                    }
                    if input_resp.changed() {
                        app.ui.world.folder_ui.error = None;
                    }
                    if input_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        submit = true;
                    }
                });
            });
            if let Some(ref err) = app.ui.world.folder_ui.error {
                ui.add(egui::Label::new(RichText::new(err).size(11.5).color(tokens.danger)).wrap().selectable(false));
            }
        });

    if cancel {
        app.ui.world.folder_ui.clear_inline_editors();
    } else if submit {
        let raw = app.ui.world.folder_ui.create_input.clone();
        if let Some((src_canvas, src_name)) = copy_target {
            let Some(local_profile) = app.session.worlds.local_account.as_ref().map(|a| a.profile) else {
                app.ui.world.folder_ui.error = Some("Local canvas storage is unavailable.".into());
                return;
            };
            match app.ui.world.folders.create_folder(local_profile, &raw) {
                Ok(folder) => {
                    app.ui.world.folder_ui.clear_inline_editors();
                    super::begin_copy_to_local(app, src_canvas, src_name, Some(folder.id));
                }
                Err(err) => {
                    app.ui.world.folder_ui.error = Some(err);
                    app.ui.world.folder_ui.create_focus_requested = true;
                }
            }
        } else {
            match app.ui.world.folders.create_folder(profile, &raw) {
                Ok(folder) => {
                    if let Some(canvas) = assign_target {
                        let live = live_canvas_ids(app);
                        let _ = app.ui.world.folders.assign_canvas(profile, canvas, Some(&folder.id), &live);
                    }
                    app.ui.world.folder_ui.view = FolderView::Folder(folder.id);
                    app.ui.world.folder_ui.clear_inline_editors();
                }
                Err(err) => {
                    app.ui.world.folder_ui.error = Some(err);
                    app.ui.world.folder_ui.create_focus_requested = true;
                }
            }
        }
    }
}

/// Compact pill strip (`Folders`, `All (N)`, and each named folder) shown whenever the account has >= 1 folder.
pub(super) fn folder_nav_strip(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, summary: &FolderMembershipSummary, tokens: &Tokens) {
    let folders: Vec<WorldFolder> = app.ui.world.folders.folders_for(profile).to_vec();
    if folders.is_empty() {
        forget_rects(ui.ctx(), ["world.folder.tab.browse", "world.folder.tab.all"]);
        return;
    }

    let total_canvases = app.session.worlds.items.len();
    let current_view = app.ui.world.folder_ui.view.clone();
    let next_view = if folders.len() <= FOLDER_NAV_WRAP_MAX {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 5.0);
            paint_folder_nav_pills(ui, &folders, &summary.counts, total_canvases, &current_view, tokens)
        })
        .inner
    } else {
        egui::ScrollArea::horizontal()
            .id_salt("world-folder-nav-scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 5.0);
                    paint_folder_nav_pills(ui, &folders, &summary.counts, total_canvases, &current_view, tokens)
                })
                .inner
            })
            .inner
    };

    if let Some(view) = next_view
        && view != app.ui.world.folder_ui.view
    {
        app.ui.world.folder_ui.view = view;
        app.ui.world.folder_ui.renaming = None;
        app.ui.world.folder_ui.pending_delete = None;
        app.ui.world.folder_ui.error = None;
    }
}

fn paint_folder_nav_pills(
    ui: &mut Ui,
    folders: &[WorldFolder],
    counts: &[usize],
    total_canvases: usize,
    current_view: &FolderView,
    tokens: &Tokens,
) -> Option<FolderView> {
    let mut next_view: Option<FolderView> = None;

    let browse_selected = *current_view == FolderView::Browse;
    let browse_resp = paint_nav_pill(ui, "grid-2x2", "Folders", None, browse_selected, 120.0, tokens);
    remember(ui, "world.folder.tab.browse", &browse_resp);
    if browse_resp.clicked() {
        next_view = Some(FolderView::Browse);
    }

    let all_selected = *current_view == FolderView::All;
    let all_resp = paint_nav_pill(ui, "layers", "All", Some(total_canvases), all_selected, 120.0, tokens);
    remember(ui, "world.folder.tab.all", &all_resp);
    if all_resp.clicked() {
        next_view = Some(FolderView::All);
    }

    let (sep_rect, _) = ui.allocate_exact_size(vec2(5.0, 22.0), Sense::hover());
    ui.painter().vline(sep_rect.center().x, (sep_rect.top() + 4.0)..=(sep_rect.bottom() - 4.0), Stroke::new(1.0, tokens.separator));

    for (idx, folder) in folders.iter().enumerate() {
        let count = counts.get(idx).copied().unwrap_or(0);
        let selected = matches!(current_view, FolderView::Folder(id) if id == &folder.id);
        let icon = if selected { "folder-open" } else { "folder" };
        let resp =
            paint_nav_pill(ui, icon, &folder.name, Some(count), selected, 168.0, tokens).on_hover_text(format!("{} · {}", folder.name, count_label(count)));
        remember(ui, &format!("world.folder.tab.{}", folder.id), &resp);
        if resp.clicked() {
            next_view = Some(FolderView::Folder(folder.id.clone()));
        }
    }
    next_view
}

fn paint_nav_pill(ui: &mut Ui, icon_name: &str, label: &str, count: Option<usize>, selected: bool, max_text_w: f32, tokens: &Tokens) -> Response {
    let font = FontId::proportional(11.5);
    let count_font = FontId::proportional(10.5);
    let count_str = count.map(|n| n.to_string());
    let (accent_fg, accent_meta) = tokens.accent_soft_text_pair(tokens.card);
    let text_color = if selected { accent_fg } else { tokens.text };
    let count_color = if selected { accent_meta } else { tokens.accessible_meta_on(tokens.field) };

    let label_galley = crate::tab_strip::elided(ui, label, font, text_color, max_text_w);
    let count_galley = count_str.as_ref().map(|s| ui.painter().layout_no_wrap(s.clone(), count_font, count_color));

    let pad_x = 8.0_f32;
    let icon_w = 12.0_f32;
    let gap = 5.0_f32;
    let count_w = count_galley.as_ref().map_or(0.0, |g| gap + g.size().x);
    let total_w = pad_x * 2.0 + icon_w + gap + label_galley.size().x + count_w;
    let (rect, resp) = ui.allocate_exact_size(vec2(total_w.ceil(), 24.0), Sense::click());

    if ui.is_rect_visible(rect) {
        let (fill, border, icon_tint) = if selected {
            (tokens.accent_soft, Stroke::new(1.0, tokens.accent), accent_fg)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, Stroke::new(1.0, tokens.accent_border), tokens.text)
        } else if resp.hovered() {
            (tokens.hover, Stroke::new(1.0, tokens.accent_border), tokens.text)
        } else {
            (tokens.field, Stroke::new(1.0, tokens.card_border), tokens.icon)
        };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, border, StrokeKind::Inside);
        let icon_rect = Rect::from_min_size(pos2(rect.left() + pad_x, rect.center().y - icon_w * 0.5), vec2(icon_w, icon_w));
        icons::paint(ui, icon_rect, icon_name, icon_w, icon_tint);
        let label_x = icon_rect.right() + gap;
        ui.painter().galley(pos2(label_x, rect.center().y - label_galley.size().y * 0.5), label_galley.clone(), text_color);
        if let Some(cg) = count_galley {
            let cx = label_x + label_galley.size().x + gap;
            ui.painter().galley(pos2(cx, rect.center().y - cg.size().y * 0.5), cg, count_color);
        }
    }

    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

struct FolderCardSnapshot {
    id: String,
    name: String,
    canvas_count: usize,
    previews: Vec<CanvasId>,
    has_active: bool,
}

fn grid_columns(width: f32) -> usize {
    if !width.is_finite() || width <= MIN_CARD_WIDTH {
        return 1;
    }
    (((width + GRID_GAP) / (MIN_CARD_WIDTH + GRID_GAP)).floor() as usize).clamp(1, 4)
}

/// Renders the 4-column aligned grid of folder cards (each with a 2×2 real canvas-thumbnail mosaic),
/// using the single-pass [`FolderMembershipSummary`] and virtualizing rows when many folders exist.
pub(super) fn folder_card_grid(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, summary: &FolderMembershipSummary, idle: bool, tokens: &Tokens) {
    let total = app.ui.world.folders.folders_for(profile).len();
    if total == 0 {
        return;
    }

    let grid_w = (ui.available_width() - 4.0).max(MIN_CARD_WIDTH);
    let cols = grid_columns(grid_w);
    let card_w = ((grid_w - GRID_GAP * (cols.saturating_sub(1) as f32)) / cols as f32).max(1.0);
    let row_count = total.div_ceil(cols);
    let stride = CARD_HEIGHT + GRID_GAP;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = GRID_GAP;
        let (first_row, last_row) = if row_count <= FOLDER_GRID_VIRTUALIZE_ROW_THRESHOLD {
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
        let snapshots: Vec<FolderCardSnapshot> = app
            .ui
            .world
            .folders
            .folders_for(profile)
            .get(start_idx..end_idx)
            .unwrap_or(&[])
            .iter()
            .enumerate()
            .map(|(offset, folder)| {
                let idx = start_idx.saturating_add(offset);
                FolderCardSnapshot {
                    id: folder.id.clone(),
                    name: folder.name.clone(),
                    canvas_count: summary.counts.get(idx).copied().unwrap_or(0),
                    previews: summary.previews.get(idx).cloned().unwrap_or_default(),
                    has_active: summary.has_active.get(idx).copied().unwrap_or(false),
                }
            })
            .collect();

        for row in first_row..last_row {
            let (row_rect, _) = ui.allocate_exact_size(vec2(grid_w, CARD_HEIGHT), Sense::hover());
            let row_offset = row.saturating_sub(first_row).saturating_mul(cols);
            for col in 0..cols {
                let Some(snap) = snapshots.get(row_offset.saturating_add(col)) else {
                    break;
                };
                let x = row_rect.left() + (col as f32) * (card_w + GRID_GAP);
                let card_rect = Rect::from_min_size(pos2(x, row_rect.top()), vec2(card_w, CARD_HEIGHT));
                draw_folder_card(app, ui, card_rect, snap, idle, tokens);
            }
        }

        let trailing_rows = row_count.saturating_sub(last_row);
        if trailing_rows > 0 {
            ui.add_space(trailing_rows as f32 * stride);
        }
    });
}

fn draw_folder_card(app: &mut PhotocraftApp, ui: &mut Ui, card_rect: Rect, snap: &FolderCardSnapshot, idle: bool, tokens: &Tokens) {
    let sense = if idle { Sense::click() } else { Sense::hover() };
    let card_resp = ui.interact(card_rect, ui.scope_id().with(("world-folder-card", snap.id.as_str())), sense);

    let fill = if snap.has_active {
        tokens.accent_soft
    } else if idle && card_resp.is_pointer_button_down_on() {
        tokens.pressed
    } else if idle && card_resp.hovered() {
        tokens.hover
    } else {
        tokens.field
    };
    let border = if snap.has_active {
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

    if snap.canvas_count == 0 {
        let icon_rect = Rect::from_center_size(pos2(thumb_band.center().x, thumb_band.center().y - 7.0), vec2(28.0, 28.0));
        icons::paint(ui, icon_rect, "folder", 26.0, tokens.text_dim.gamma_multiply(0.75));
        ui.painter().text(
            pos2(thumb_band.center().x, thumb_band.center().y + 18.0),
            Align2::CENTER_CENTER,
            "Empty folder",
            FontId::proportional(10.5),
            tokens.text_dim,
        );
    } else {
        let inner = thumb_band.shrink(4.0);
        let gap = 3.0_f32;
        let cell_w = ((inner.width() - gap) * 0.5).max(8.0);
        let cell_h = ((inner.height() - gap) * 0.5).max(8.0);
        for slot in 0..4usize {
            let cx = slot % 2;
            let cy = slot / 2;
            let cell = Rect::from_min_size(pos2(inner.left() + (cx as f32) * (cell_w + gap), inner.top() + (cy as f32) * (cell_h + gap)), vec2(cell_w, cell_h));
            if let Some(&cid) = snap.previews.get(slot) {
                super::thumbnails::paint_mini(app, ui, cid, cell, tokens);
            } else {
                ui.painter().rect(
                    cell,
                    CornerRadius::same(2),
                    tokens.field.gamma_multiply(0.65),
                    Stroke::new(1.0, tokens.card_border.gamma_multiply(0.45)),
                    StrokeKind::Inside,
                );
            }
        }
    }

    // Top-right corner menu button on the folder card (Rename / Delete / Open).
    let menu_btn_rect = Rect::from_min_size(pos2(thumb_band.right() - 25.0, thumb_band.top() + 4.0), vec2(21.0, 21.0));
    let menu_popup_id = Id::unique(("world-folder-card-menu", snap.id.as_str()));
    let menu_open = Popup::is_id_open(ui.ctx(), menu_popup_id);
    let menu_resp =
        ui.interact(menu_btn_rect, ui.scope_id().with(("world-folder-card-menu-btn", snap.id.as_str())), if idle { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(menu_btn_rect) {
        let (btn_fill, btn_border, btn_icon) = if menu_open || (idle && menu_resp.hovered()) {
            (tokens.card, Stroke::new(1.0, tokens.accent_border), tokens.text)
        } else if card_resp.hovered() {
            (tokens.card, Stroke::new(1.0, tokens.card_border), tokens.text)
        } else {
            (tokens.card.gamma_multiply(0.92), Stroke::new(1.0, tokens.card_border), tokens.icon)
        };
        ui.painter().rect(menu_btn_rect, CornerRadius::same(CHIP_RADIUS), btn_fill, btn_border, StrokeKind::Inside);
        icons::paint(ui, menu_btn_rect, "pencil", 11.5, btn_icon);
    }
    menu_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, idle, format!("Manage folder {}", snap.name)));
    let menu_resp = menu_resp.on_hover_text("Rename or remove folder").on_hover_cursor(CursorIcon::PointingHand);
    remember(ui, &format!("world.folder.menu.{}", snap.id), &menu_resp);

    let mut folder_action: Option<FolderMenuAction> = None;
    Popup::from_toggle_button_response(&menu_resp)
        .id(menu_popup_id)
        .align(RectAlign::BOTTOM_END)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(6), tokens))
        .show(|ui| {
            ui.set_min_width(156.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            if popup_menu_row(ui, Some("folder-open"), "Open folder", false, false, tokens).clicked() {
                folder_action = Some(FolderMenuAction::Open);
                ui.close();
            }
            if popup_menu_row(ui, Some("pencil"), "Rename folder…", false, false, tokens).clicked() {
                folder_action = Some(FolderMenuAction::Rename);
                ui.close();
            }
            crate::widgets::hairline(ui);
            if popup_menu_row(ui, Some("trash"), "Delete folder…", false, true, tokens).clicked() {
                folder_action = Some(FolderMenuAction::Delete);
                ui.close();
            }
        });

    let footer_rect = Rect::from_min_max(pos2(card_rect.left() + 8.0, thumb_band.bottom() + 6.0), pos2(card_rect.right() - 8.0, card_rect.bottom() - 6.0));
    let mut footer_ui = ui.new_child(UiBuilder::new().max_rect(footer_rect).layout(Layout::top_down(Align::Min)));
    footer_ui.set_clip_rect(footer_ui.clip_rect().intersect(footer_rect));
    footer_ui.spacing_mut().item_spacing.y = 2.0;
    let (title_color, meta_color) = if snap.has_active { tokens.accent_soft_text_pair(tokens.card) } else { (tokens.text, tokens.text_dim) };

    // Line 1: folder icon + name
    let title_w = footer_ui.available_width().max(1.0);
    let (title_rect, _) = footer_ui.allocate_exact_size(vec2(title_w, 16.0), Sense::hover());
    let icon_rect = Rect::from_min_size(pos2(title_rect.left(), title_rect.center().y - 6.0), vec2(12.0, 12.0));
    let folder_icon_tint = if snap.has_active { title_color } else { tokens.accent };
    icons::paint(&footer_ui, icon_rect, "folder", 12.0, folder_icon_tint);
    let name_max_w = (title_rect.width() - 17.0).max(8.0);
    let name_galley = crate::tab_strip::elided(&footer_ui, &snap.name, crate::theme::semibold(12.0), title_color, name_max_w);
    footer_ui.painter().galley(pos2(icon_rect.right() + 5.0, title_rect.center().y - name_galley.size().y * 0.5), name_galley, title_color);

    // Line 2: canvas count + optional active indicator
    let meta_font = FontId::proportional(10.5);
    let count_text = count_label(snap.canvas_count);
    let (meta_rect, _) = footer_ui.allocate_exact_size(vec2(title_w, 13.0), Sense::hover());
    let active_tag = if snap.has_active { Some("active") } else { None };
    let active_galley = active_tag.map(|tag| footer_ui.painter().layout_no_wrap(tag.to_owned(), meta_font.clone(), title_color));
    let right_w = active_galley.as_ref().map_or(0.0, |g| g.size().x + 6.0);
    let left_max_w = (meta_rect.width() - right_w).max(8.0);
    let count_galley = crate::tab_strip::elided(&footer_ui, &count_text, meta_font, meta_color, left_max_w);
    footer_ui.painter().galley(pos2(meta_rect.left(), meta_rect.center().y - count_galley.size().y * 0.5), count_galley, meta_color);
    if let Some(ag) = active_galley {
        let ax = (meta_rect.right() - ag.size().x).max(meta_rect.left());
        footer_ui.painter().galley(pos2(ax, meta_rect.center().y - ag.size().y * 0.5), ag, title_color);
    }

    card_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, idle, snap.has_active, &snap.name));
    let card_resp = card_resp.on_hover_text(format!("{}\n{}", snap.name, count_text));
    let card_resp = if idle { card_resp.on_hover_cursor(CursorIcon::PointingHand) } else { card_resp };
    remember(ui, &format!("world.folder.card.{}", snap.id), &card_resp);

    card_resp.context_menu(|ui| {
        if ui.button("Open folder").clicked() {
            folder_action = Some(FolderMenuAction::Open);
            ui.close();
        }
        if ui.button("Rename folder…").clicked() {
            folder_action = Some(FolderMenuAction::Rename);
            ui.close();
        }
        ui.separator();
        if ui.button(RichText::new("Delete folder…").color(tokens.danger)).clicked() {
            folder_action = Some(FolderMenuAction::Delete);
            ui.close();
        }
    });

    if let Some(action) = folder_action {
        match action {
            FolderMenuAction::Open => {
                app.ui.world.folder_ui.view = FolderView::Folder(snap.id.clone());
                app.ui.world.folder_ui.clear_inline_editors();
            }
            FolderMenuAction::Rename => {
                app.ui.world.folder_ui.view = FolderView::Folder(snap.id.clone());
                app.ui.world.folder_ui.begin_rename(snap.id.clone(), snap.name.clone());
            }
            FolderMenuAction::Delete => {
                app.ui.world.folder_ui.view = FolderView::Folder(snap.id.clone());
                app.ui.world.folder_ui.begin_delete(snap.id.clone(), snap.name.clone());
            }
        }
    } else if idle && card_resp.clicked() && !menu_resp.clicked() && !menu_resp.hovered() && !menu_open {
        app.ui.world.folder_ui.view = FolderView::Folder(snap.id.clone());
        app.ui.world.folder_ui.clear_inline_editors();
    }
}

#[derive(Clone, Copy)]
enum FolderMenuAction {
    Open,
    Rename,
    Delete,
}

/// Active folder header bar (`← Folders`, folder title/count, `+ Add canvases`, `Rename`, `Delete`).
pub(super) fn active_folder_header(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, info: ActiveFolderInfo<'_>, idle: bool, tokens: &Tokens) {
    let ActiveFolderInfo { id: folder_id, name: folder_name, canvas_count } = info;
    let is_renaming = app.ui.world.folder_ui.renaming.as_ref().is_some_and(|(id, _)| id == folder_id);
    let is_deleting = app.ui.world.folder_ui.pending_delete.as_ref().is_some_and(|(id, _)| id == folder_id);

    Frame::NONE
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, if is_renaming { tokens.accent_border } else { tokens.card_border }))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            ui.spacing_mut().item_spacing.y = 6.0;

            if is_renaming {
                forget_rects(
                    ui.ctx(),
                    [
                        "world.folder.back",
                        "world.folder.addCanvases",
                        "world.folder.rename",
                        "world.folder.delete",
                        "world.folder.deleteConfirm",
                        "world.folder.deleteCancel",
                    ],
                );
                active_folder_rename_row(app, ui, profile, folder_id, tokens);
                return;
            }
            forget_rects(ui.ctx(), ["world.folder.renameInput", "world.folder.renameSave", "world.folder.renameCancel"]);

            if is_deleting {
                forget_rects(ui.ctx(), ["world.folder.back", "world.folder.addCanvases", "world.folder.rename", "world.folder.delete"]);
                active_folder_delete_row(app, ui, profile, folder_id, folder_name, canvas_count, tokens);
                return;
            }
            forget_rects(ui.ctx(), ["world.folder.deleteConfirm", "world.folder.deleteCancel"]);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let back_resp = paint_icon_label_button(ui, "chevron-left", "Folders", idle, tokens);
                remember(ui, "world.folder.back", &back_resp);
                if idle && back_resp.clicked() {
                    app.ui.world.folder_ui.view = FolderView::Browse;
                    app.ui.world.folder_ui.clear_inline_editors();
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let del_resp = ui
                        .add_enabled(idle, matte_secondary_button(tokens, "Delete").min_size(vec2(0.0, 24.0)))
                        .on_hover_text("Remove this folder (canvases inside stay safe)");
                    remember(ui, "world.folder.delete", &del_resp);
                    if idle && del_resp.clicked() {
                        app.ui.world.folder_ui.begin_delete(folder_id.to_owned(), folder_name.to_owned());
                    }

                    let rename_resp = ui.add_enabled(idle, matte_secondary_button(tokens, "Rename").min_size(vec2(0.0, 24.0)));
                    remember(ui, "world.folder.rename", &rename_resp);
                    if idle && rename_resp.clicked() {
                        app.ui.world.folder_ui.begin_rename(folder_id.to_owned(), folder_name.to_owned());
                    }

                    add_canvases_button(
                        app,
                        ui,
                        profile,
                        AddCanvasesBtn { folder_id, control_id: "world.folder.addCanvases", label: "+ Add canvases", idle },
                        tokens,
                    );

                    let title_w = ui.available_width().max(40.0);
                    ui.allocate_ui_with_layout(vec2(title_w, 24.0), Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (icon_rect, _) = ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                        icons::paint(ui, icon_rect, "folder-open", 15.0, tokens.accent);
                        let meta_text = format!("· {}", count_label(canvas_count));
                        let meta_galley = ui.painter().layout_no_wrap(meta_text.clone(), FontId::proportional(11.5), tokens.accessible_meta_on(tokens.field));
                        let name_max_w = (ui.available_width() - meta_galley.size().x - 10.0).max(24.0);
                        let name_galley = crate::tab_strip::elided(ui, folder_name, crate::theme::semibold(13.5), tokens.text, name_max_w);
                        let (nr, name_resp) = ui.allocate_exact_size(vec2(name_galley.size().x, 20.0), Sense::hover());
                        ui.painter().galley(pos2(nr.left(), nr.center().y - name_galley.size().y * 0.5), name_galley, tokens.text);
                        name_resp.on_hover_text(folder_name);
                        ui.add(egui::Label::new(RichText::new(meta_text).size(11.5).color(tokens.accessible_meta_on(tokens.field))).selectable(false));
                    });
                });
            });
        });
}

fn active_folder_rename_row(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, folder_id: &str, tokens: &Tokens) {
    let mut save = false;
    let mut cancel = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (icon_rect, _) = ui.allocate_exact_size(vec2(16.0, 22.0), Sense::hover());
        icons::paint(ui, icon_rect, "folder-open", 14.0, tokens.accent);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let cancel_resp = ui.add(matte_secondary_button(tokens, "Cancel").min_size(vec2(0.0, 24.0)));
            remember(ui, "world.folder.renameCancel", &cancel_resp);
            if cancel_resp.clicked() {
                cancel = true;
            }
            let can_save = app.ui.world.folder_ui.renaming.as_ref().is_some_and(|(_, d)| !d.trim().is_empty());
            let save_resp = ui.add_enabled(can_save, matte_primary_button_enabled(tokens, "Save", can_save).min_size(vec2(0.0, 24.0)));
            remember(ui, "world.folder.renameSave", &save_resp);
            if save_resp.clicked() {
                save = true;
            }
            let field_w = ui.available_width().max(100.0);
            if let Some((_, ref mut draft)) = app.ui.world.folder_ui.renaming {
                let input_resp = ui.add(egui::TextEdit::singleline(draft).char_limit(MAX_FOLDER_NAME_CHARS).desired_width(field_w).hint_text("Folder name"));
                remember(ui, "world.folder.renameInput", &input_resp);
                if app.ui.world.folder_ui.rename_focus_requested {
                    input_resp.request_focus();
                    app.ui.world.folder_ui.rename_focus_requested = false;
                }
                if input_resp.changed() {
                    app.ui.world.folder_ui.error = None;
                }
                if input_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    save = true;
                }
            }
        });
    });
    if let Some(ref err) = app.ui.world.folder_ui.error {
        ui.add(egui::Label::new(RichText::new(err).size(11.5).color(tokens.danger)).wrap().selectable(false));
    }

    if cancel {
        app.ui.world.folder_ui.renaming = None;
        app.ui.world.folder_ui.rename_focus_requested = false;
        app.ui.world.folder_ui.error = None;
    } else if save && let Some((_, draft)) = app.ui.world.folder_ui.renaming.clone() {
        match app.ui.world.folders.rename_folder(profile, folder_id, &draft) {
            Ok(_) => {
                app.ui.world.folder_ui.renaming = None;
                app.ui.world.folder_ui.rename_focus_requested = false;
                app.ui.world.folder_ui.error = None;
            }
            Err(err) => {
                app.ui.world.folder_ui.error = Some(err);
                app.ui.world.folder_ui.rename_focus_requested = true;
            }
        }
    }
}

fn active_folder_delete_row(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    profile: scene::OwnerId,
    folder_id: &str,
    folder_name: &str,
    canvas_count: usize,
    tokens: &Tokens,
) {
    let prompt = if canvas_count == 0 {
        format!("Remove empty folder \"{folder_name}\"?")
    } else if canvas_count == 1 {
        format!("Remove folder \"{folder_name}\"? Its 1 canvas won't be deleted — it will move back to Unfiled.")
    } else {
        format!("Remove folder \"{folder_name}\"? Its {canvas_count} canvases won't be deleted — they will move back to Unfiled.")
    };
    ui.add(egui::Label::new(RichText::new(prompt).size(12.0).color(tokens.text)).wrap().selectable(false));
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let confirm_resp = ui.add(matte_danger_button(tokens, "Remove folder", true).min_size(vec2(0.0, 24.0)));
            remember(ui, "world.folder.deleteConfirm", &confirm_resp);
            let cancel_resp = ui.add(matte_secondary_button(tokens, "Cancel").min_size(vec2(0.0, 24.0)));
            remember(ui, "world.folder.deleteCancel", &cancel_resp);

            if confirm_resp.clicked() {
                app.ui.world.folders.delete_folder(profile, folder_id);
                app.ui.world.folder_ui.view = FolderView::Browse;
                app.ui.world.folder_ui.clear_inline_editors();
            } else if cancel_resp.clicked() {
                app.ui.world.folder_ui.pending_delete = None;
            }
        });
    });
}

struct AddCanvasesBtn<'a> {
    folder_id: &'a str,
    control_id: &'a str,
    label: &'a str,
    idle: bool,
}

fn add_canvases_button(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, btn: AddCanvasesBtn<'_>, tokens: &Tokens) {
    let AddCanvasesBtn { folder_id, control_id, label, idle } = btn;
    let btn_resp = ui.add_enabled(idle, matte_secondary_button(tokens, label).min_size(vec2(0.0, 24.0)));
    remember(ui, control_id, &btn_resp);

    let popup_id = Id::unique(("world-folder-add-canvases", control_id, folder_id));
    let mut assign_cid: Option<CanvasId> = None;

    Popup::from_toggle_button_response(&btn_resp)
        .id(popup_id)
        .align(RectAlign::BOTTOM_END)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(8), tokens))
        .show(|ui| {
            ui.set_min_width(224.0);
            ui.set_max_width(280.0);
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add(egui::Label::new(RichText::new("Add canvases to this folder").font(crate::theme::semibold(11.5)).color(tokens.text)).selectable(false));

            let candidate_indices = app.ui.world.folders.indices_not_in_folder(profile, folder_id, app.session.worlds.items.iter().map(|item| item.canvas));

            if candidate_indices.is_empty() {
                ui.add(
                    egui::Label::new(RichText::new("All your canvases are already in this folder.").size(11.0).color(tokens.text_dim)).wrap().selectable(false),
                );
            } else {
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    egui::ScrollArea::vertical()
                        .id_salt(("world-folder-add-scroll", control_id, folder_id))
                        .max_height(210.0)
                        .auto_shrink([false, true])
                        .show_rows(ui, POPUP_ROW_HEIGHT, candidate_indices.len(), |ui, range| {
                            for row in range {
                                let Some(item) = candidate_indices.get(row).and_then(|&idx| app.session.worlds.items.get(idx)) else {
                                    continue;
                                };
                                let subtitle = app.ui.world.folders.folder_for_canvas(profile, item.canvas).map(|f| format!("from {}", f.name));
                                if popup_canvas_pick_row(ui, &item.name, subtitle.as_deref(), tokens).clicked() {
                                    assign_cid = Some(item.canvas);
                                }
                            }
                        });
                });
            }
        });

    if let Some(cid) = assign_cid {
        let live = live_canvas_ids(app);
        let _ = app.ui.world.folders.assign_canvas(profile, cid, Some(folder_id), &live);
    }
}

/// Calm empty-state card inside an open folder that currently has zero canvases.
pub(super) fn empty_folder_card(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    profile: scene::OwnerId,
    folder_id: &str,
    folder_name: &str,
    idle: bool,
    tokens: &Tokens,
) {
    let has_other_canvases = app.ui.world.folders.has_canvas_outside_folder(profile, folder_id, app.session.worlds.items.iter().map(|item| item.canvas));

    Frame::NONE
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "No canvases in \"{folder_name}\" yet. Create a new canvas above to add it straight here, or add an existing canvas."
                    ))
                    .color(tokens.text_dim),
                )
                .wrap()
                .selectable(false),
            );
            if has_other_canvases {
                add_canvases_button(
                    app,
                    ui,
                    profile,
                    AddCanvasesBtn { folder_id, control_id: "world.folder.emptyAdd", label: "Add existing canvases…", idle },
                    tokens,
                );
            } else {
                forget_rects(ui.ctx(), ["world.folder.emptyAdd"]);
            }
        });
}

/// Clears tracked `Copy to Local` popup hit-rects for one canvas card once its popup/menu closes.
pub(super) fn forget_card_copy_rects(ctx: &egui::Context, canvas: CanvasId, local_folders: &[WorldFolder]) {
    let cid = canvas.as_str();
    forget_rect(ctx, &format!("world.card.copyToLocal.{cid}.unfiled"));
    forget_rect(ctx, &format!("world.card.copyToLocal.{cid}.newFolder"));
    for folder in local_folders {
        forget_rect(ctx, &format!("world.card.copyToLocal.{cid}.folder.{}", folder.id));
    }
}

/// Paints the optional folder badge chip (in `All` view) and the top-right move-to-folder icon
/// button with its popup on a canvas card's thumbnail band. Returns `true` when the folder button
/// or popup should suppress the card's click-to-open action.
pub(super) fn card_folder_controls(app: &mut PhotocraftApp, ui: &mut Ui, profile: scene::OwnerId, overlay: CardFolderOverlay<'_>, tokens: &Tokens) -> bool {
    let CardFolderOverlay { thumb_band, canvas, canvas_name, current_folder_id, current_folder_name, show_badge, card_hovered, idle } = overlay;
    let btn_size = 21.0_f32;
    let btn_rect = Rect::from_min_size(pos2(thumb_band.right() - btn_size - 4.0, thumb_band.top() + 4.0), vec2(btn_size, btn_size));

    // Optional top-left folder badge in flat `All` view so users see where each canvas is filed.
    if show_badge && let Some(fname) = current_folder_name {
        let max_chip_w = (btn_rect.left() - thumb_band.left() - 10.0).max(0.0);
        if max_chip_w >= 34.0 {
            let font = FontId::proportional(10.0);
            let galley = crate::tab_strip::elided(ui, fname, font, tokens.text, (max_chip_w - 22.0).max(8.0));
            let chip_w = (20.0 + galley.size().x).min(max_chip_w);
            let chip_rect = Rect::from_min_size(pos2(thumb_band.left() + 4.0, thumb_band.top() + 4.0), vec2(chip_w, 18.0));
            ui.painter().rect(
                chip_rect,
                CornerRadius::same(CHIP_RADIUS),
                tokens.card.gamma_multiply(0.95),
                Stroke::new(1.0, tokens.card_border),
                StrokeKind::Inside,
            );
            let icon_rect = Rect::from_min_size(pos2(chip_rect.left() + 4.0, chip_rect.center().y - 5.0), vec2(10.0, 10.0));
            icons::paint(ui, icon_rect, "folder", 10.0, tokens.text_dim);
            ui.painter().galley(pos2(icon_rect.right() + 3.0, chip_rect.center().y - galley.size().y * 0.5), galley, tokens.text);
        }
    }

    let popup_id = Id::unique(("world-card-folder-popup", canvas.as_str()));
    let popup_open = Popup::is_id_open(ui.ctx(), popup_id);
    let btn_resp = ui.interact(btn_rect, ui.scope_id().with(("world-card-folder-btn", canvas.as_str())), if idle { Sense::click() } else { Sense::hover() });

    if ui.is_rect_visible(btn_rect) {
        let in_folder = current_folder_id.is_some();
        let (fill, border, icon_tint) = if popup_open || (idle && btn_resp.hovered()) {
            (tokens.card, Stroke::new(1.0, tokens.accent_border), tokens.text)
        } else if card_hovered || in_folder {
            (tokens.card.gamma_multiply(0.94), Stroke::new(1.0, if in_folder { tokens.accent_border } else { tokens.card_border }), tokens.text)
        } else {
            (tokens.card.gamma_multiply(0.90), Stroke::new(1.0, tokens.card_border), tokens.icon)
        };
        ui.painter().rect(btn_rect, CornerRadius::same(CHIP_RADIUS), fill, border, StrokeKind::Inside);
        icons::paint(ui, btn_rect, "folder", 12.0, icon_tint);
    }

    let can_copy_local = !app.session.worlds.is_local() && app.session.worlds.local_available() && app.session.worlds.local_account.is_some();
    let tip = match (current_folder_name, can_copy_local) {
        (Some(fname), true) => format!("Folder: {fname} — move to folder or copy to Local"),
        (Some(fname), false) => format!("Folder: {fname} — click to move or remove"),
        (None, true) => "Move to folder or copy to Local".to_owned(),
        (None, false) => "Move canvas to folder".to_owned(),
    };
    btn_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, idle, &tip));
    let btn_resp = btn_resp.on_hover_text(&tip);
    let btn_resp = if idle { btn_resp.on_hover_cursor(CursorIcon::PointingHand) } else { btn_resp };
    remember(ui, &format!("world.card.folder.{}", canvas.as_str()), &btn_resp);

    let mut chosen: Option<CardMoveChoice> = None;
    Popup::from_toggle_button_response(&btn_resp)
        .id(popup_id)
        .align(RectAlign::BOTTOM_END)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(popup_frame(ui, Margin::same(6), tokens))
        .show(|ui| {
            chosen = render_move_menu_contents(app, ui, profile, canvas, current_folder_id, tokens);
        });

    let popup_open_after = Popup::is_id_open(ui.ctx(), popup_id);
    if !popup_open_after && !Popup::is_any_open(ui.ctx()) {
        let local_folders = app.session.worlds.local_account.as_ref().map_or(&[][..], |a| app.ui.world.folders.folders_for(a.profile));
        forget_card_copy_rects(ui.ctx(), canvas, local_folders);
    }

    if let Some(choice) = chosen {
        apply_card_move_choice(app, profile, canvas, canvas_name, choice);
    }

    btn_resp.clicked() || btn_resp.hovered() || popup_open || popup_open_after
}

/// Right-click context menu on a canvas card to organize it into folders (and copy Shared canvases to Local).
pub(super) fn card_folder_context_menu(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    profile: scene::OwnerId,
    canvas: CanvasId,
    canvas_name: &str,
    current_folder_id: Option<&str>,
    tokens: &Tokens,
) {
    if let Some(choice) = render_move_menu_contents(app, ui, profile, canvas, current_folder_id, tokens) {
        apply_card_move_choice(app, profile, canvas, canvas_name, choice);
    }
}

enum CardMoveChoice {
    Assign(Option<String>),
    NewFolderForCanvas,
    CopyToLocal(Option<String>),
    CopyToNewLocalFolder,
}

fn render_move_menu_contents(
    app: &PhotocraftApp,
    ui: &mut Ui,
    profile: scene::OwnerId,
    canvas: CanvasId,
    current_folder_id: Option<&str>,
    tokens: &Tokens,
) -> Option<CardMoveChoice> {
    let folders: Vec<WorldFolder> = app.ui.world.folders.folders_for(profile).to_vec();
    let mut chosen: Option<CardMoveChoice> = None;

    ui.set_min_width(196.0);
    ui.set_max_width(248.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.add(egui::Label::new(RichText::new("Move to folder").font(crate::theme::semibold(11.5)).color(tokens.text_dim)).selectable(false));

    if folders.is_empty() {
        ui.add(egui::Label::new(RichText::new("No folders yet.").size(11.0).color(tokens.text_dim)).selectable(false));
    } else {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            egui::ScrollArea::vertical().id_salt("world-card-move-folders").max_height(156.0).auto_shrink([false, true]).show_rows(
                ui,
                POPUP_ROW_HEIGHT,
                folders.len(),
                |ui, range| {
                    for idx in range {
                        let Some(folder) = folders.get(idx) else {
                            continue;
                        };
                        let is_current = current_folder_id == Some(folder.id.as_str());
                        if popup_menu_row(ui, Some("folder"), &folder.name, is_current, false, tokens).clicked() {
                            if !is_current {
                                chosen = Some(CardMoveChoice::Assign(Some(folder.id.clone())));
                            }
                            ui.close();
                        }
                    }
                },
            );
        });
    }

    if current_folder_id.is_some() {
        crate::widgets::hairline(ui);
        if popup_menu_row(ui, Some("x"), "Remove from folder", false, false, tokens).clicked() {
            chosen = Some(CardMoveChoice::Assign(None));
            ui.close();
        }
    }

    crate::widgets::hairline(ui);
    if popup_menu_row(ui, Some("folder-plus"), "New folder…", false, false, tokens).clicked() {
        chosen = Some(CardMoveChoice::NewFolderForCanvas);
        ui.close();
    }

    if !app.session.worlds.is_local()
        && app.session.worlds.local_available()
        && let Some(local_profile) = app.session.worlds.local_account.as_ref().map(|a| a.profile)
    {
        chosen = chosen.or_else(|| render_copy_to_local_menu_section(app, ui, local_profile, canvas, tokens));
    }

    chosen
}

fn render_copy_to_local_menu_section(
    app: &PhotocraftApp,
    ui: &mut Ui,
    local_profile: scene::OwnerId,
    canvas: CanvasId,
    tokens: &Tokens,
) -> Option<CardMoveChoice> {
    let local_folders: Vec<WorldFolder> = app.ui.world.folders.folders_for(local_profile).to_vec();
    let cid = canvas.as_str();
    let mut chosen = None;

    crate::widgets::hairline(ui);
    ui.add(egui::Label::new(RichText::new("Copy to Local").font(crate::theme::semibold(11.5)).color(tokens.text_dim)).selectable(false));

    let unfiled_resp = popup_menu_row(ui, Some("copy"), "Local (Unfiled)", false, false, tokens);
    remember(ui, &format!("world.card.copyToLocal.{cid}.unfiled"), &unfiled_resp);
    if unfiled_resp.clicked() {
        chosen = Some(CardMoveChoice::CopyToLocal(None));
        ui.close();
    }

    if !local_folders.is_empty() {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            egui::ScrollArea::vertical().id_salt(("world-card-copy-local-folders", cid)).max_height(132.0).auto_shrink([false, true]).show_rows(
                ui,
                POPUP_ROW_HEIGHT,
                local_folders.len(),
                |ui, range| {
                    for idx in range {
                        let Some(folder) = local_folders.get(idx) else {
                            continue;
                        };
                        let resp = popup_menu_row(ui, Some("folder"), &folder.name, false, false, tokens);
                        remember(ui, &format!("world.card.copyToLocal.{cid}.folder.{}", folder.id), &resp);
                        if resp.clicked() {
                            chosen = Some(CardMoveChoice::CopyToLocal(Some(folder.id.clone())));
                            ui.close();
                        }
                    }
                },
            );
        });
    }

    let new_local_resp = popup_menu_row(ui, Some("folder-plus"), "+ New local folder…", false, false, tokens);
    remember(ui, &format!("world.card.copyToLocal.{cid}.newFolder"), &new_local_resp);
    if new_local_resp.clicked() {
        chosen = Some(CardMoveChoice::CopyToNewLocalFolder);
        ui.close();
    }

    chosen
}

fn apply_card_move_choice(app: &mut PhotocraftApp, profile: scene::OwnerId, canvas: CanvasId, canvas_name: &str, choice: CardMoveChoice) {
    match choice {
        CardMoveChoice::Assign(folder_id) => {
            let live = live_canvas_ids(app);
            let _ = app.ui.world.folders.assign_canvas(profile, canvas, folder_id.as_deref(), &live);
        }
        CardMoveChoice::NewFolderForCanvas => {
            app.ui.world.folder_ui.begin_create(Some(canvas));
        }
        CardMoveChoice::CopyToLocal(local_folder_id) => {
            super::begin_copy_to_local(app, canvas, canvas_name.to_owned(), local_folder_id);
        }
        CardMoveChoice::CopyToNewLocalFolder => {
            app.ui.world.folder_ui.begin_create_local_for_copy(canvas, canvas_name.to_owned());
        }
    }
}

fn paint_icon_label_button(ui: &mut Ui, icon_name: &str, label: &str, enabled: bool, tokens: &Tokens) -> Response {
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let pad_x = 7.0_f32;
    let icon_w = 12.0_f32;
    let gap = 4.0_f32;
    let width = pad_x * 2.0 + icon_w + gap + galley.size().x;
    let (rect, resp) = ui.allocate_exact_size(vec2(width.ceil(), 24.0), if enabled { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(rect) {
        let (fill, border, fg) = if !enabled {
            (tokens.field, Stroke::new(1.0, tokens.field_border), tokens.text_dim)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, Stroke::new(1.0, tokens.accent_border), tokens.text)
        } else if resp.hovered() {
            (tokens.hover, Stroke::new(1.0, tokens.accent_border), tokens.text)
        } else {
            (tokens.card, Stroke::new(1.0, tokens.field_border), tokens.text)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, border, StrokeKind::Inside);
        let icon_rect = Rect::from_min_size(pos2(rect.left() + pad_x, rect.center().y - icon_w * 0.5), vec2(icon_w, icon_w));
        icons::paint(ui, icon_rect, icon_name, icon_w, fg);
        let text_galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(11.5), fg);
        ui.painter().galley(pos2(icon_rect.right() + gap, rect.center().y - text_galley.size().y * 0.5), text_galley, fg);
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp }
}

fn popup_menu_row(ui: &mut Ui, icon_name: Option<&str>, label: &str, checked: bool, danger: bool, tokens: &Tokens) -> Response {
    let w = ui.available_width().max(140.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() {
            tokens.hover
        } else if checked {
            tokens.accent_soft.gamma_multiply(0.65)
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), fill);
        }
        let fg = if danger {
            tokens.danger
        } else if checked {
            tokens.accent_soft_text_pair(tokens.card).0
        } else {
            tokens.text
        };
        let mut cursor_x = rect.left() + 6.0;
        if let Some(icon) = icon_name {
            let icon_rect = Rect::from_min_size(pos2(cursor_x, rect.center().y - 6.0), vec2(12.0, 12.0));
            let tint = if danger {
                tokens.danger
            } else if checked {
                fg
            } else {
                tokens.icon
            };
            icons::paint(ui, icon_rect, icon, 12.0, tint);
            cursor_x = icon_rect.right() + 6.0;
        }
        let check_reserve = if checked { 18.0 } else { 6.0 };
        let max_w = (rect.right() - cursor_x - check_reserve).max(16.0);
        let galley = crate::tab_strip::elided(ui, label, FontId::proportional(11.5), fg, max_w);
        ui.painter().galley(pos2(cursor_x, rect.center().y - galley.size().y * 0.5), galley, fg);
        if checked {
            let check_rect = Rect::from_min_size(pos2(rect.right() - 18.0, rect.center().y - 6.0), vec2(12.0, 12.0));
            icons::paint(ui, check_rect, "check", 12.0, fg);
        }
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, checked, label));
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

fn popup_canvas_pick_row(ui: &mut Ui, name: &str, subtitle: Option<&str>, tokens: &Tokens) -> Response {
    let w = ui.available_width().max(180.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    if ui.is_rect_visible(rect) {
        if resp.is_pointer_button_down_on() {
            ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.pressed);
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let icon_rect = Rect::from_min_size(pos2(rect.left() + 6.0, rect.center().y - 5.5), vec2(11.0, 11.0));
        icons::paint(ui, icon_rect, "plus", 11.0, tokens.accent);
        let sub_galley = subtitle.map(|s| ui.painter().layout_no_wrap(s.to_owned(), FontId::proportional(10.0), tokens.text_dim));
        let sub_w = sub_galley.as_ref().map_or(0.0, |g| g.size().x + 8.0);
        let name_x = icon_rect.right() + 6.0;
        let max_name_w = (rect.right() - name_x - sub_w - 6.0).max(24.0);
        let name_galley = crate::tab_strip::elided(ui, name, FontId::proportional(11.5), tokens.text, max_name_w);
        ui.painter().galley(pos2(name_x, rect.center().y - name_galley.size().y * 0.5), name_galley, tokens.text);
        if let Some(sg) = sub_galley {
            let sx = (rect.right() - sg.size().x - 6.0).max(name_x);
            ui.painter().galley(pos2(sx, rect.center().y - sg.size().y * 0.5), sg, tokens.text_dim);
        }
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, name));
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_engine::scene::{OwnerId, shared::DeviceId, world_protocol::CanvasSummary};
    use photocraft_engine::worlds::Account;

    #[test]
    fn add_canvases_popup_virtualizes_thousands_of_candidates_with_show_rows() {
        let owner = OwnerId::new(&"1".repeat(32)).unwrap();
        let device = DeviceId::new(&"2".repeat(32)).unwrap();
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: owner, device });
        let folder = app.ui.world.folders.create_folder(owner, "Local Sketchbooks").unwrap();

        let total = 3_000usize;
        app.session.worlds.items = (1..=total)
            .map(|n| CanvasSummary {
                canvas: CanvasId::new(&format!("{n:032x}")).unwrap(),
                owner,
                name: format!("Canvas {n:04}"),
                initial_name: format!("Canvas {n:04}"),
                revision: 1,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            })
            .collect();

        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 600.0));
        let popup_id = Id::unique(("world-folder-add-canvases", "world.folder.addCanvases", folder.id.as_str()));
        Popup::open_id(&ctx, popup_id);

        let mut last_shapes = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                let tokens = Tokens::get(ui.ctx());
                add_canvases_button(
                    &mut app,
                    ui,
                    owner,
                    AddCanvasesBtn { folder_id: &folder.id, control_id: "world.folder.addCanvases", label: "+ Add canvases", idle: true },
                    &tokens,
                );
            });
            last_shapes = out.shapes;
            out.textures_delta.clear();
        }

        fn count_canvas_labels(shape: &egui::Shape, count: &mut usize) {
            match shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Canvas ") => *count += 1,
                egui::Shape::Vec(v) => v.iter().for_each(|s| count_canvas_labels(s, count)),
                _ => {}
            }
        }
        let mut rendered_rows = 0usize;
        for cs in &last_shapes {
            count_canvas_labels(&cs.shape, &mut rendered_rows);
        }
        assert!(rendered_rows > 0, "expected visible candidate rows in + Add canvases popup");
        assert!(rendered_rows < 32, "expected show_rows virtualization to cap rendered rows well below {total}, got {rendered_rows}");
    }
}
