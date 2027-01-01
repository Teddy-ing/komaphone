//! Hideable right dock (`[ Draw | World ]` in Shared mode, `[ Draw | Canvas ]` in Local mode)
//! and shared section helpers for Unified Canvases.
//!
//! All durable mutations route through the existing `komaphone.world.*` and `tools.*` engine
//! commands. Zero nested `ScrollArea`s are placed inside the right dock.
use super::{PhotocraftApp, Tokens, WorldDockTab, button, json, remember, reviewing, run, scene};
use crate::komaphone_account::semantic_emerald;
use crate::komaphone_dock::{self, DockHost};
use crate::komaphone_workspace::forget_rects;
use egui::{Align, Color32, CornerRadius, CursorIcon, FontId, Layout, Margin, Rect, Response, RichText, Sense, Stroke, StrokeKind, pos2, vec2};
use photocraft_engine::scene::shared::TourStop;

const RIGHT_DOCK_WIDTH: f32 = komaphone_dock::DEFAULT_DOCK_WIDTH;
const DOCK_HEADER_HEIGHT: f32 = 24.0;
const INLINE_VIRTUALIZE_THRESHOLD: usize = 16;

pub(super) const CONTROL_RADIUS: u8 = 4;
pub(super) const CHIP_RADIUS: u8 = 3;

const DOCK_TAB_IDS: [&str; 3] = ["world.dock.tab.draw", "world.dock.tab.world", "world.sidebar.toggle"];

const COPY_TO_LOCAL_DOCK_IDS: [&str; 4] =
    ["world.canvas.copyLocalFolder", "world.canvas.newLocalFolderInput", "world.canvas.newLocalFolderConfirm", "komaphone.world.copyToLocal"];

const RECOVERY_SECTION_IDS: [&str; 3] = ["world.section.recovery", "komaphone.world.recovery", "komaphone.world.recovery.resume"];

const MEDIA_SECTION_IDS: [&str; 6] = [
    "world.section.media",
    "world.source.clear",
    "komaphone.world.remix.prepare",
    "komaphone.world.remix.place",
    "komaphone.world.remix.paste",
    "komaphone.world.stroke.paste",
];

const ACTIVE_WORLD_SECTION_IDS: [&str; 27] = [
    "world.section.bookmarks",
    "world.section.review",
    "world.section.tours",
    "world.section.media",
    "world.section.export",
    "world.section.canvas",
    "world.dock.openShare",
    "world.source.clear",
    "world.rename",
    "world.canvas.folder",
    "world.export.path",
    "world.export.png",
    "world.export.gif",
    "world.export.sequence",
    "world.export.archive",
    "world.review.speed",
    "world.review.scrub",
    "world.review.loadHistory",
    "world.tour.scrub",
    "komaphone.world.rename",
    "komaphone.world.delete",
    "komaphone.world.bookmark",
    "komaphone.world.tour.put",
    "komaphone.world.remix.prepare",
    "komaphone.world.remix.place",
    "komaphone.world.remix.paste",
    "komaphone.world.stroke.paste",
];

const GENERAL_WORLD_SECTION_IDS: [&str; 7] = [
    "world.dock.openGallery",
    "world.section.restore",
    "world.restore.path",
    "komaphone.world.restore",
    "world.section.recovery",
    "komaphone.world.recovery",
    "komaphone.world.recovery.resume",
];

/// Only materialize controls for visible rows; collection limits are not paint budgets.
/// Use outside parent `ScrollArea`s (for example inside modals and combo-box popups).
pub(super) fn list_rows(ui: &mut egui::Ui, id: &'static str, lines: usize, count: usize, row: impl FnMut(&mut egui::Ui, usize)) {
    list_rows_bounded(ui, id, lines, count, [64.0, 240.0], row);
}

fn list_rows_bounded(ui: &mut egui::Ui, id: &'static str, lines: usize, count: usize, height_bounds: [f32; 2], mut row: impl FnMut(&mut egui::Ui, usize)) {
    if count == 0 {
        return;
    }
    let max_h = height_bounds[1].max(18.0);
    let min_h = height_bounds[0].clamp(0.0, max_h);
    let line = (ui.text_style_height(&egui::TextStyle::Body) + 5.0).max(18.0);
    let height = line * lines as f32 + ui.spacing().item_spacing.y * lines.saturating_sub(1) as f32;
    egui::ScrollArea::vertical().id_salt(id).min_scrolled_height(min_h).max_height(max_h).auto_shrink([false, true]).show_rows(
        ui,
        height,
        count,
        |ui, range| {
            let row_width = (ui.available_width() - 8.0).max(1.0);
            for index in range {
                ui.push_id(index, |ui| {
                    ui.allocate_ui(vec2(row_width, height), |ui| {
                        ui.set_min_height(height);
                        row(ui, index);
                    });
                });
            }
        },
    );
}

/// Render rows inside an enclosing `ScrollArea` without creating a nested `ScrollArea`.
/// Virtualizes against `ui.clip_rect()` once `count` exceeds [`INLINE_VIRTUALIZE_THRESHOLD`].
pub(super) fn inline_rows(ui: &mut egui::Ui, lines: usize, count: usize, mut row: impl FnMut(&mut egui::Ui, usize)) {
    if count == 0 {
        return;
    }
    if count <= INLINE_VIRTUALIZE_THRESHOLD {
        for index in 0..count {
            ui.push_id(index, |ui| {
                row(ui, index);
            });
        }
        return;
    }
    let line = (ui.text_style_height(&egui::TextStyle::Body) + 5.0).max(18.0);
    let spacing_y = ui.spacing().item_spacing.y;
    let height = (line * lines as f32 + spacing_y * lines.saturating_sub(1) as f32).max(18.0);
    let stride = (height + spacing_y).max(1.0);
    let top_y = ui.cursor().top();
    let clip = ui.clip_rect();
    let (first, last) = if clip.top().is_finite() && clip.bottom().is_finite() && top_y.is_finite() {
        let start = (((clip.top() - top_y) / stride).floor().max(0.0) as usize).saturating_sub(1).min(count);
        let end = (((clip.bottom() - top_y) / stride).ceil().max(0.0) as usize).saturating_add(1).min(count);
        (start, end.clamp(start, start.saturating_add(64).min(count)))
    } else {
        (0, count.min(32))
    };
    if first > 0 {
        ui.add_space(first as f32 * stride);
    }
    let row_width = ui.available_width().max(1.0);
    for index in first..last {
        ui.push_id(index, |ui| {
            ui.allocate_ui(vec2(row_width, height), |ui| {
                ui.set_min_height(height);
                row(ui, index);
            });
        });
    }
    let trailing = count.saturating_sub(last);
    if trailing > 0 {
        ui.add_space(trailing as f32 * stride);
    }
}

pub(super) fn matte_primary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    matte_primary_button_enabled(tokens, label, true)
}

pub(super) fn matte_primary_button_enabled<'a>(tokens: &Tokens, label: &'a str, enabled: bool) -> egui::Button<'a> {
    if !enabled {
        return egui::Button::new(RichText::new(label).color(tokens.text_dim))
            .fill(tokens.field)
            .stroke(Stroke::new(1.0, tokens.field_border))
            .corner_radius(CornerRadius::same(CONTROL_RADIUS));
    }
    let border = if tokens.bevel { tokens.field_border } else { tokens.accent_border };
    egui::Button::new(RichText::new(label).color(tokens.primary_text))
        .fill(tokens.primary_bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
}

pub(super) fn matte_secondary_button<'a>(tokens: &Tokens, label: &'a str) -> egui::Button<'a> {
    egui::Button::new(RichText::new(label).color(tokens.text))
        .fill(tokens.field)
        .stroke(Stroke::new(1.0, tokens.field_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
}

/// WCAG AA danger button colors (`(fill, border, foreground)`) derived from `theme::Tokens` across
/// all dark and light themes (`SK-D17`).
pub(super) fn danger_button_colors(tokens: &Tokens, enabled: bool) -> (Color32, Color32, Color32) {
    if !enabled {
        return (tokens.field, tokens.field_border, tokens.text_dim);
    }
    let (fill, border, fg, _) = crate::komaphone_rooms::kick_confirm_colors(tokens);
    (fill, border, fg)
}

pub(super) fn matte_danger_button<'a>(tokens: &Tokens, label: &'a str, enabled: bool) -> egui::Button<'a> {
    let (fill, border, fg) = danger_button_colors(tokens, enabled);
    egui::Button::new(RichText::new(label).color(fg).strong()).fill(fill).stroke(Stroke::new(1.0, border)).corner_radius(CornerRadius::same(CONTROL_RADIUS))
}

pub(super) fn paint_segment(ui: &egui::Ui, rect: Rect, resp: &Response, label: &str, selected: bool, enabled: bool, tokens: &Tokens) {
    let (fill, text_color) = if selected {
        if enabled { (tokens.primary_bg, tokens.primary_text) } else { (tokens.hover, tokens.text_dim) }
    } else if enabled && resp.hovered() {
        (tokens.hover, tokens.text)
    } else {
        (Color32::TRANSPARENT, tokens.text_dim)
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), fill);
    }
    if resp.has_focus() && enabled {
        ui.painter().rect_stroke(rect, CornerRadius::same(CHIP_RADIUS), Stroke::new(1.0, tokens.accent), StrokeKind::Inside);
    }
    let galley = crate::tab_strip::elided(ui, label, FontId::proportional(11.5), text_color, (rect.width() - 8.0).max(8.0));
    ui.painter().galley(pos2(rect.center().x - galley.size().x * 0.5, rect.center().y - galley.size().y * 0.5), galley, text_color);
}

fn forget_world_tab_rects(ctx: &egui::Context) {
    forget_rects(ctx, ACTIVE_WORLD_SECTION_IDS);
    forget_rects(ctx, GENERAL_WORLD_SECTION_IDS);
    forget_rects(ctx, COPY_TO_LOCAL_DOCK_IDS);
}

pub(super) fn forget_dock_rects(ctx: &egui::Context, include_tabs: bool) {
    if include_tabs {
        forget_rects(ctx, DOCK_TAB_IDS);
    }
    super::layers_panel::forget_rects(ctx);
    komaphone_dock::forget_controls(ctx);
    forget_world_tab_rects(ctx);
}

fn paint_left_panel_edge(ui: &egui::Ui, margin: Margin, color: Color32) {
    let inner = ui.max_rect();
    let outer = Rect::from_min_max(
        pos2(inner.left() - f32::from(margin.left), inner.top() - f32::from(margin.top)),
        pos2(inner.right() + f32::from(margin.right), inner.bottom() + f32::from(margin.bottom)),
    );
    ui.painter().with_clip_rect(outer.intersect(ui.ctx().content_rect())).vline(outer.left() + 0.5, outer.y_range(), Stroke::new(1.0, color));
}

fn paint_double_chevron_right(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.5, color);
    let half_h = 3.5;
    for dx in [-2.0_f32, 2.0_f32] {
        painter.line_segment([pos2(c.x + dx - 1.75, c.y - half_h), pos2(c.x + dx + 1.75, c.y)], stroke);
        painter.line_segment([pos2(c.x + dx + 1.75, c.y), pos2(c.x + dx - 1.75, c.y + half_h)], stroke);
    }
}

/// Hideable right dock with `[ Draw | World ]` (Shared) or `[ Draw | Canvas ]` (Local) tabs.
/// Returns immediately (and forgets dock-only rects) when collapsed or mode is not ready.
pub(super) fn right_dock(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if !super::is_right_dock_visible(app) || !app.session.worlds.ready() {
        forget_dock_rects(ui.ctx(), true);
        komaphone_dock::forget_preset_rects(ui.ctx(), &app.session.tools.presets);
        return;
    }
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::same(8);
    egui::Panel::right("world-right-dock")
        .exact_size(RIGHT_DOCK_WIDTH)
        .resizable(false)
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin))
        .show(ui, |ui| {
            paint_left_panel_edge(ui, margin, tokens.separator);
            right_dock_header(app, ui, &tokens);
            ui.add_space(6.0);
            crate::widgets::hairline(ui);
            ui.add_space(6.0);
            if !super::is_right_dock_visible(app) {
                forget_dock_rects(ui.ctx(), false);
                komaphone_dock::forget_preset_rects(ui.ctx(), &app.session.tools.presets);
                return;
            }
            let idle = !app.ui.world.has_stranded_draft();
            match app.ui.world.active_drawer {
                WorldDockTab::Draw => {
                    forget_world_tab_rects(ui.ctx());
                    komaphone_dock::show_stacked_dock(app, ui, DockHost::World, |app, ui| {
                        super::layers_panel::show(app, ui, idle);
                    });
                }
                WorldDockTab::World => {
                    super::layers_panel::forget_rects(ui.ctx());
                    komaphone_dock::forget_controls(ui.ctx());
                    komaphone_dock::forget_preset_rects(ui.ctx(), &app.session.tools.presets);
                    egui::ScrollArea::vertical()
                        .id_salt(("world-right-dock-scroll", "world"))
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            world_tab(app, ui, idle, &tokens);
                        });
                }
            }
        });
}

fn right_dock_header(app: &mut PhotocraftApp, ui: &mut egui::Ui, tokens: &Tokens) {
    let active = app.ui.world.active_drawer;
    let world_label = if app.session.worlds.is_local() { "Canvas" } else { "World" };
    let tabs = [(WorldDockTab::Draw, "Draw", "world.dock.tab.draw"), (WorldDockTab::World, world_label, "world.dock.tab.world")];
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let strip_w = (ui.available_width() - 30.0).max(120.0);
        let (outer, outer_resp) = ui.allocate_exact_size(vec2(strip_w, DOCK_HEADER_HEIGHT), Sense::hover());
        if ui.is_rect_visible(outer) {
            ui.painter().rect(outer, CornerRadius::same(CONTROL_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        }
        let inner = outer.shrink(2.0);
        let gap = 1.0;
        let seg_w = ((inner.width() - gap) / 2.0).max(1.0);
        for (idx, (tab, label, control_id)) in tabs.into_iter().enumerate() {
            let left = inner.left() + (idx as f32) * (seg_w + gap);
            let right = if idx == 1 { inner.right() } else { left + seg_w };
            let seg_rect = Rect::from_min_max(pos2(left, inner.top()), pos2(right, inner.bottom()));
            let seg_resp = ui.interact(seg_rect, outer_resp.id.with(control_id), Sense::click());
            let selected = active == tab;
            if ui.is_rect_visible(seg_rect) {
                paint_segment(ui, seg_rect, &seg_resp, label, selected, true, tokens);
            }
            seg_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
            let seg_resp = seg_resp.on_hover_cursor(CursorIcon::PointingHand);
            remember(ui, control_id, &seg_resp);
            if seg_resp.clicked() {
                app.ui.world.active_drawer = tab;
            }
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (hide_rect, hide_resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
            if ui.is_rect_visible(hide_rect) {
                let (fill, border, ink) = if hide_resp.is_pointer_button_down_on() {
                    (tokens.pressed, Stroke::new(1.0, tokens.field_border), tokens.text)
                } else if hide_resp.hovered() {
                    (tokens.hover, Stroke::new(1.0, tokens.field_border), tokens.text)
                } else {
                    (Color32::TRANSPARENT, Stroke::NONE, tokens.icon)
                };
                if fill != Color32::TRANSPARENT || border != Stroke::NONE {
                    ui.painter().rect(hide_rect, CornerRadius::same(CONTROL_RADIUS), fill, border, StrokeKind::Inside);
                }
                paint_double_chevron_right(ui.painter(), hide_rect, ink);
            }
            hide_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Hide panel"));
            let hide_resp = hide_resp.on_hover_text("Hide panel").on_hover_cursor(CursorIcon::PointingHand);
            remember(ui, "world.sidebar.toggle", &hide_resp);
            if hide_resp.clicked() {
                super::set_right_dock_visible(app, false);
            }
        });
    });
}

#[derive(Clone, Copy)]
struct CanvasMeta {
    canvas: scene::CanvasId,
    owner: bool,
    epoch: u64,
    imported: bool,
    idle: bool,
}

fn world_tab(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, tokens: &Tokens) {
    let is_local = app.session.worlds.is_local();
    let has_source = !is_local && app.ui.world.source.is_some();
    let has_active = app.session.worlds.active.is_some();
    if has_source {
        place_gallery_artwork_card(app, ui, idle, has_active, tokens);
        ui.add_space(4.0);
    }

    let Some((meta, active_name, bookmarks, is_reviewing)) = app.session.worlds.active.as_ref().map(|active| {
        let owner = app.session.worlds.active_account().is_some_and(|a| a.profile == active.info.owner);
        let is_reviewing = active.viewer.review.as_ref().is_some_and(|r| r.interval.is_some());
        (
            CanvasMeta { canvas: active.info.canvas, owner, epoch: active.info.epoch, imported: active.canonical.import_origin.is_some(), idle },
            active.info.name.clone(),
            active.viewer.bookmarks.clone(),
            is_reviewing,
        )
    }) else {
        forget_rects(ui.ctx(), ACTIVE_WORLD_SECTION_IDS);
        forget_rects(ui.ctx(), COPY_TO_LOCAL_DOCK_IDS);
        ui.add(egui::Label::new(RichText::new("No canvas open yet.").size(11.5).color(tokens.text_dim)).wrap().selectable(false));
        ui.add_space(4.0);
        let open_gallery = ui.add(matte_primary_button(tokens, "Canvas Gallery...").min_size(vec2(ui.available_width().max(120.0), 26.0)));
        remember(ui, "world.dock.openGallery", &open_gallery);
        if open_gallery.clicked() {
            app.ui.world.canvas_gallery_open = true;
        }
        ui.add_space(4.0);
        let restore = egui::CollapsingHeader::new("Restore an archive")
            .id_salt("world-section-restore-empty")
            .default_open(false)
            .show(ui, |ui| restore_archive(app, ui, idle));
        remember(ui, "world.section.restore", &restore.header_response);
        if is_local {
            forget_rects(ui.ctx(), RECOVERY_SECTION_IDS);
        } else {
            let recovery = egui::CollapsingHeader::new("Saved edits needing review")
                .id_salt("world-section-recovery-empty")
                .default_open(false)
                .show(ui, |ui| recovery_section(app, ui, idle));
            remember(ui, "world.section.recovery", &recovery.header_response);
        }
        world_tab_footer(ui, tokens);
        return;
    };

    let bookmarks_sec = egui::CollapsingHeader::new("Bookmarks")
        .id_salt("world-section-bookmarks")
        .default_open(true)
        .show(ui, |ui| bookmarks_section(app, ui, idle, &bookmarks));
    remember(ui, "world.section.bookmarks", &bookmarks_sec.header_response);

    let review_title = if is_local { "History replay" } else { "Since you were away" };
    let review_sec = egui::CollapsingHeader::new(review_title).id_salt("world-section-review").default_open(is_reviewing).show(ui, |ui| review(app, ui, idle));
    remember(ui, "world.section.review", &review_sec.header_response);

    let tours_sec = egui::CollapsingHeader::new("Guided tours").id_salt("world-section-tours").default_open(false).show(ui, |ui| tours(app, ui, idle));
    remember(ui, "world.section.tours", &tours_sec.header_response);

    if is_local {
        forget_rects(ui.ctx(), MEDIA_SECTION_IDS);
    } else {
        let media_sec = egui::CollapsingHeader::new("Placed media")
            .id_salt("world-section-media")
            .default_open(false)
            .show(ui, |ui| placed_media_section(app, ui, idle, has_source));
        remember(ui, "world.section.media", &media_sec.header_response);
    }

    let export_sec = egui::CollapsingHeader::new("Export").id_salt("world-section-export").default_open(false).show(ui, |ui| export_section(app, ui, idle));
    remember(ui, "world.section.export", &export_sec.header_response);

    let canvas_sec = egui::CollapsingHeader::new("Canvas options")
        .id_salt("world-section-canvas")
        .default_open(false)
        .show(ui, |ui| canvas_options_section(app, ui, meta, &active_name, tokens));
    remember(ui, "world.section.canvas", &canvas_sec.header_response);
    if canvas_sec.body_returned.is_none() {
        forget_rects(ui.ctx(), GENERAL_WORLD_SECTION_IDS);
        forget_rects(ui.ctx(), COPY_TO_LOCAL_DOCK_IDS);
        forget_rects(ui.ctx(), ["world.dock.openShare", "world.rename", "world.canvas.folder", "komaphone.world.rename", "komaphone.world.delete"]);
    }
    world_tab_footer(ui, tokens);
}

fn world_tab_footer(ui: &mut egui::Ui, tokens: &Tokens) {
    ui.add_space(12.0);
    let version = format!("Komaphone v{}", env!("CARGO_PKG_VERSION"));
    ui.add(egui::Label::new(RichText::new(version).size(10.5).color(tokens.accessible_meta_on(tokens.chrome))).selectable(false));
    ui.add_space(16.0);
}

fn place_gallery_artwork_card(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, has_active: bool, tokens: &Tokens) {
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.accent_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(RichText::new("Place Gallery Artwork").font(crate::theme::semibold(12.0)).color(tokens.text)).selectable(false));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let dismiss = ui.small_button("Dismiss").on_hover_text("Clear pending Gallery artwork");
                    remember(ui, "world.source.clear", &dismiss);
                    if dismiss.clicked() {
                        app.ui.world.source = None;
                    }
                });
            });
            if app.ui.world.source.is_none() {
                return;
            }
            if has_active {
                source_placement_controls(app, ui, idle);
                if app.session.worlds.assets.prepared().is_some() {
                    place_button(app, ui, "Place prepared result", "komaphone.world.remix.place", idle && !reviewing(app));
                }
            } else {
                ui.add(
                    egui::Label::new(RichText::new("Open a canvas to place the selected Gallery artwork.").size(11.0).color(tokens.text_dim))
                        .wrap()
                        .selectable(false),
                );
            }
        });
}

fn source_placement_controls(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some(source) = app.ui.world.source.clone() else { return };
    let kind = if source.frame.is_some() { "Selected still" } else { "Complete game result" };
    ui.label(kind);
    button(
        app,
        ui,
        "Prepare this source",
        "komaphone.world.remix.prepare",
        json!({"room":source.room,"game":source.game,"chain":source.chain,"frame":source.frame,"fps":source.fps,"looping":source.looping}),
        idle,
    );
}

fn bookmarks_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, bookmarks: &[scene::Bookmark]) {
    let label = ui.add(egui::Label::new("Bookmark name").selectable(false));
    ui.add(egui::TextEdit::singleline(&mut app.ui.world.bookmark).desired_width(ui.available_width().max(120.0))).labelled_by(label.id);
    button(app, ui, "Save this view", "komaphone.world.bookmark", json!({"name":app.ui.world.bookmark}), idle);
    if bookmarks.is_empty() {
        ui.small("No bookmarks saved yet.");
    } else {
        inline_rows(ui, 2, bookmarks.len(), |ui, index| {
            let Some(bookmark) = bookmarks.get(index) else { return };
            ui.horizontal(|ui| {
                button(app, ui, &bookmark.name, "komaphone.world.go", json!({"name":bookmark.name}), idle);
            });
            ui.horizontal(|ui| {
                button(app, ui, "Auto zoom", "komaphone.world.go", json!({"name":bookmark.name,"animate":true}), idle);
                button(app, ui, "Remove", "komaphone.world.bookmark.remove", json!({"name":bookmark.name}), idle);
            });
        });
    }
    if let Some(flight) = app.session.worlds.flight.clone() {
        ui.horizontal(|ui| {
            button(
                app,
                ui,
                if flight.paused { "Resume" } else { "Pause" },
                "komaphone.world.flight",
                json!({"state":if flight.paused{"resume"}else{"pause"}}),
                idle,
            );
            button(app, ui, "Cancel", "komaphone.world.flight", json!({"state":"cancel"}), idle);
        });
    }
}

fn canvas_options_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, meta: CanvasMeta, canvas_name: &str, tokens: &Tokens) {
    let is_local = app.session.worlds.is_local();
    if meta.imported {
        ui.small("Restored from an archive. Historical credits are recorded from that file.");
    }
    let btn_w = ui.available_width().max(120.0);
    let label = ui.add(egui::Label::new("Canvas name").selectable(false));
    let rename_input = ui.add(egui::TextEdit::singleline(&mut app.ui.world.rename).desired_width(btn_w)).labelled_by(label.id);
    remember(ui, "world.rename", &rename_input);
    let rename_enabled = meta.idle && meta.owner && app.session.is_enabled("komaphone.world.rename");
    let rename_btn = ui.add_enabled(rename_enabled, matte_secondary_button(tokens, "Rename").min_size(vec2(btn_w, 24.0)));
    remember(ui, "komaphone.world.rename", &rename_btn);
    if rename_btn.clicked() && !app.ui.world.unfinished() {
        run(app, "komaphone.world.rename", json!({"canvas":meta.canvas,"name":app.ui.world.rename}));
    }

    if let Some(profile) = app.session.worlds.active_account().map(|a| a.profile) {
        let folders = app.ui.world.folders.folders_for(profile).to_vec();
        if !folders.is_empty() {
            ui.add_space(4.0);
            ui.add(egui::Label::new("Folder").selectable(false));
            let current_id = app.ui.world.folders.folder_id_for_canvas(profile, meta.canvas).map(str::to_owned);
            let current_label =
                current_id.as_deref().and_then(|fid| folders.iter().find(|f| f.id == fid)).map_or_else(|| "None (Unfiled)".to_owned(), |f| f.name.clone());
            let mut next_folder: Option<Option<String>> = None;
            let combo_resp = craft_ui::ComboBox::from_id_salt("world-active-canvas-folder").width(btn_w).selected_text(&current_label).show_ui(ui, |ui| {
                if ui.selectable_label(current_id.is_none(), "None (Unfiled)").clicked() {
                    next_folder = Some(None);
                }
                for folder in &folders {
                    let selected = current_id.as_deref() == Some(folder.id.as_str());
                    if ui.selectable_label(selected, &folder.name).clicked() {
                        next_folder = Some(Some(folder.id.clone()));
                    }
                }
            });
            remember(ui, "world.canvas.folder", &combo_resp.response);
            if let Some(chosen) = next_folder {
                let live: Vec<scene::CanvasId> = app.session.worlds.items.iter().map(|i| i.canvas).collect();
                let _ = app.ui.world.folders.assign_canvas(profile, meta.canvas, chosen.as_deref(), &live);
            }
        } else {
            forget_rects(ui.ctx(), ["world.canvas.folder"]);
        }
    }

    ui.add_space(4.0);
    let gallery_btn = ui.add(matte_secondary_button(tokens, "Canvas Gallery...").min_size(vec2(btn_w, 24.0)));
    remember(ui, "world.dock.openGallery", &gallery_btn);
    if gallery_btn.clicked() {
        app.ui.world.canvas_gallery_open = true;
    }
    if is_local {
        forget_rects(ui.ctx(), ["world.dock.openShare"]);
        forget_rects(ui.ctx(), COPY_TO_LOCAL_DOCK_IDS);
    } else {
        let share_btn = ui.add(matte_secondary_button(tokens, "Share & Members...").min_size(vec2(btn_w, 24.0)));
        remember(ui, "world.dock.openShare", &share_btn);
        if share_btn.clicked() {
            app.ui.world.share_modal_open = true;
        }
        if app.session.worlds.local_available()
            && let Some(local_profile) = app.session.worlds.local_account.as_ref().map(|a| a.profile)
        {
            copy_to_local_dock_section(app, ui, local_profile, meta, canvas_name, btn_w, tokens);
        } else {
            forget_rects(ui.ctx(), COPY_TO_LOCAL_DOCK_IDS);
        }
    }
    if meta.owner {
        ui.add_space(2.0);
        // `komaphone.world.delete` refuses while requests/edits are pending;
        // keeping the button visually enabled avoids blinking on every stroke ACK.
        let delete_enabled = meta.idle && app.session.is_enabled("komaphone.world.delete");
        let delete_btn = ui.add_enabled(delete_enabled, matte_danger_button(tokens, "Move canvas to Trash", delete_enabled).min_size(vec2(btn_w, 24.0)));
        remember(ui, "komaphone.world.delete", &delete_btn);
        if delete_btn.clicked() && !app.ui.world.unfinished() {
            app.ui.world.pending_trash = Some(super::PendingTrashCanvas { canvas: meta.canvas, name: canvas_name.to_owned(), expected_epoch: meta.epoch });
        }
    }

    ui.add_space(4.0);
    let restore = egui::CollapsingHeader::new("Restore an archive")
        .id_salt("world-section-restore")
        .default_open(false)
        .show(ui, |ui| restore_archive(app, ui, meta.idle));
    remember(ui, "world.section.restore", &restore.header_response);

    if is_local {
        forget_rects(ui.ctx(), RECOVERY_SECTION_IDS);
    } else {
        let recovery = egui::CollapsingHeader::new("Saved edits needing review")
            .id_salt("world-section-recovery")
            .default_open(false)
            .show(ui, |ui| recovery_section(app, ui, meta.idle));
        remember(ui, "world.section.recovery", &recovery.header_response);
    }
}

fn copy_to_local_dock_section(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    local_profile: scene::OwnerId,
    meta: CanvasMeta,
    canvas_name: &str,
    btn_w: f32,
    tokens: &Tokens,
) {
    if let Some(target_id) = app.ui.world.copy_local_folder_target.as_deref()
        && app.ui.world.folders.folder_by_id(local_profile, target_id).is_none()
    {
        app.ui.world.copy_local_folder_target = None;
    }
    let local_folders = app.ui.world.folders.folders_for(local_profile).to_vec();
    let current_id = app.ui.world.copy_local_folder_target.clone();
    let current_label =
        current_id.as_deref().and_then(|fid| local_folders.iter().find(|f| f.id == fid)).map_or_else(|| "Local (Unfiled)".to_owned(), |f| f.name.clone());

    ui.add_space(4.0);
    ui.add(egui::Label::new("Copy to Local").selectable(false));
    let mut start_new_folder = false;
    let combo_resp = craft_ui::ComboBox::from_id_salt("world-copy-local-folder").width(btn_w).selected_text(&current_label).show_ui(ui, |ui| {
        if ui.selectable_label(current_id.is_none(), "Local (Unfiled)").clicked() {
            app.ui.world.copy_local_folder_target = None;
            app.ui.world.dock_new_local_folder = None;
            app.ui.world.dock_new_local_folder_error = None;
        }
        for folder in &local_folders {
            let selected = current_id.as_deref() == Some(folder.id.as_str());
            if ui.selectable_label(selected, &folder.name).clicked() {
                app.ui.world.copy_local_folder_target = Some(folder.id.clone());
                app.ui.world.dock_new_local_folder = None;
                app.ui.world.dock_new_local_folder_error = None;
            }
        }
        ui.separator();
        if ui.selectable_label(false, "+ New local folder…").clicked() {
            start_new_folder = true;
        }
    });
    remember(ui, "world.canvas.copyLocalFolder", &combo_resp.response);
    if start_new_folder {
        app.ui.world.dock_new_local_folder = Some(String::new());
        app.ui.world.dock_new_local_folder_error = None;
    }

    if app.ui.world.dock_new_local_folder.is_some() {
        dock_new_local_folder_inline(app, ui, local_profile, btn_w, tokens);
    } else {
        forget_rects(ui.ctx(), ["world.canvas.newLocalFolderInput", "world.canvas.newLocalFolderConfirm"]);
    }

    let copy_busy = app.ui.world.pending_copy_to_local.is_some() || app.session.worlds.copy_to_local.as_ref().is_some_and(|s| s.busy);
    let can_copy = meta.idle && !copy_busy && app.session.is_enabled("komaphone.world.copyToLocal");
    let copy_btn = ui
        .add_enabled(can_copy, matte_secondary_button(tokens, "Copy to Local").min_size(vec2(btn_w, 24.0)))
        .on_hover_text("Save a local offline copy of this shared canvas on this PC");
    remember(ui, "komaphone.world.copyToLocal", &copy_btn);
    if copy_btn.clicked() && !app.ui.world.unfinished() {
        let target_folder = app.ui.world.copy_local_folder_target.clone();
        super::begin_copy_to_local(app, meta.canvas, canvas_name.to_owned(), target_folder);
    }

    if !app.ui.world.canvas_gallery_open {
        dock_copy_to_local_status(app, ui, btn_w, tokens);
    }
}

fn dock_new_local_folder_inline(app: &mut PhotocraftApp, ui: &mut egui::Ui, local_profile: scene::OwnerId, btn_w: f32, tokens: &Tokens) {
    let mut draft = app.ui.world.dock_new_local_folder.clone().unwrap_or_default();
    let mut submit = false;
    let mut cancel = false;
    ui.add_space(2.0);
    let input = ui.add(egui::TextEdit::singleline(&mut draft).desired_width(btn_w).hint_text("Local folder name"));
    remember(ui, "world.canvas.newLocalFolderInput", &input);
    if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        submit = true;
    }
    ui.horizontal(|ui| {
        let confirm = ui.add(matte_primary_button(tokens, "Create").min_size(vec2(0.0, 22.0)));
        remember(ui, "world.canvas.newLocalFolderConfirm", &confirm);
        if confirm.clicked() {
            submit = true;
        }
        if ui.add(matte_secondary_button(tokens, "Cancel").min_size(vec2(0.0, 22.0))).clicked() {
            cancel = true;
        }
    });
    if let Some(err) = app.ui.world.dock_new_local_folder_error.as_deref() {
        ui.add(egui::Label::new(RichText::new(err).size(11.0).color(tokens.danger)).wrap().selectable(false));
    }
    if cancel {
        app.ui.world.dock_new_local_folder = None;
        app.ui.world.dock_new_local_folder_error = None;
    } else if submit {
        match app.ui.world.folders.create_folder(local_profile, &draft) {
            Ok(folder) => {
                app.ui.world.copy_local_folder_target = Some(folder.id);
                app.ui.world.dock_new_local_folder = None;
                app.ui.world.dock_new_local_folder_error = None;
            }
            Err(err) => {
                app.ui.world.dock_new_local_folder = Some(draft);
                app.ui.world.dock_new_local_folder_error = Some(err);
            }
        }
    } else {
        app.ui.world.dock_new_local_folder = Some(draft);
    }
}

fn dock_copy_to_local_status(app: &mut PhotocraftApp, ui: &mut egui::Ui, btn_w: f32, tokens: &Tokens) {
    if let Some(status) = app.session.worlds.copy_to_local.clone().filter(|s| s.busy) {
        ui.add_space(2.0);
        ui.add(egui::Label::new(RichText::new(&status.message).size(11.0).color(tokens.text_dim)).wrap().selectable(false));
        if status.total > 0 {
            ui.add(egui::ProgressBar::new((status.completed as f32 / status.total as f32).clamp(0.0, 1.0)).desired_height(6.0));
        }
        let cancel = ui.add(matte_secondary_button(tokens, "Cancel copy").min_size(vec2(btn_w, 22.0)));
        remember(ui, "world.copyToLocal.cancel", &cancel);
        if cancel.clicked() {
            app.ui.world.pending_copy_to_local = None;
            run(app, "komaphone.world.copyToLocal.cancel", json!({}));
        }
    } else if let Some(notice) = app.ui.world.copy_completed_notice.clone() {
        ui.add_space(2.0);
        let summary = match notice.folder_name.as_deref() {
            Some(fname) => format!("Saved to Local folder \"{fname}\"."),
            None => "Saved to Local Canvases.".to_owned(),
        };
        ui.horizontal(|ui| {
            let (dot_rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().circle_filled(dot_rect.center(), 3.5, semantic_emerald(tokens));
            ui.add(egui::Label::new(RichText::new(summary).size(11.0).color(tokens.text)).wrap().selectable(false));
        });
        let open_btn = ui.add(matte_primary_button(tokens, "Open in Local").min_size(vec2(btn_w, 22.0)));
        remember(ui, "world.copyToLocal.openLocal", &open_btn);
        if open_btn.clicked() {
            super::open_copied_local_canvas(app, notice.local_canvas, notice.folder_id);
        }
    } else if let Some(err) = app.session.worlds.copy_to_local.as_ref().and_then(|s| s.error.clone()) {
        ui.add_space(2.0);
        ui.add(egui::Label::new(RichText::new(err).size(11.0).color(tokens.danger)).wrap().selectable(false));
    }
}

fn person_index(people: &[scene::world_protocol::Person], profile: scene::OwnerId) -> Option<usize> {
    // The engine validates strictly ordered profile pages before adding them.
    people.binary_search_by_key(&profile, |person| person.profile).ok()
}

pub(super) fn display_name(app: &PhotocraftApp, profile: scene::OwnerId) -> &str {
    person_index(&app.session.worlds.people, profile)
        .and_then(|index| app.session.worlds.people.get(index))
        .map_or("Member", |person| person.display_name.as_str())
}

pub(super) fn credit_name(app: &PhotocraftApp, profile: scene::OwnerId) -> String {
    if let Some(origin) = app.session.worlds.active.as_ref().and_then(|active| active.canonical.import_origin.as_ref())
        && let Some(original) = origin.original_author(profile)
    {
        if origin.actors.iter().filter(|actor| actor.original == original).count() > 1 {
            return format!("Archive author {} · {}", original.as_str().get(..8).unwrap_or_default(), profile.as_str().get(..8).unwrap_or_default());
        }
        return format!("Archive author {}", original.as_str().get(..8).unwrap_or_default());
    }
    display_name(app, profile).to_owned()
}

fn directory_index(row: usize, excluded: Option<usize>) -> usize {
    row.saturating_add(usize::from(excluded.is_some_and(|index| row >= index)))
}

pub(crate) fn member_locate_camera(app: &PhotocraftApp, profile: scene::OwnerId) -> Option<scene::Camera> {
    let local_device = app.session.worlds.account.as_ref().map(|account| account.device);
    app.session.worlds.peers.iter().find(|p| p.profile == profile && local_device != Some(p.device)).map(|p| p.camera.clone())
}

#[cfg(test)]
pub(super) fn members_for_test(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, owner: bool) {
    members_section(app, ui, idle, owner);
    invitations_section(app, ui, idle, owner);
}

pub(super) fn members_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, owner: bool) {
    let tokens = Tokens::get(ui.ctx());
    ui.horizontal(|ui| {
        let hdr = ui.add(egui::Label::new(RichText::new("Members").font(crate::theme::semibold(12.5)).color(tokens.text)).selectable(false));
        remember(ui, "world.section.people", &hdr);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let refresh = ui.add(matte_secondary_button(&tokens, "Refresh people and members"));
            remember(ui, "world.people.refresh", &refresh);
            if refresh.clicked() {
                run(app, "komaphone.world.people", json!({}));
                run(app, "komaphone.world.members", json!({}));
            }
        });
    });
    if app.session.worlds.members.is_empty() {
        ui.add(egui::Label::new(RichText::new("No members loaded yet.").size(11.5).color(tokens.text_dim)).selectable(false));
    } else {
        // `egui::Modal` centers its area, so `available_rect_before_wrap().height()` starts at half the viewport;
        // lift `min_scrolled_height` up to the bounded budget while `auto_shrink([false, true])` still collapses for 1-2 rows.
        let list_h = (ui.ctx().content_rect().height() - 400.0).clamp(96.0, 240.0);
        list_rows_bounded(ui, "world-member-list", 1, app.session.worlds.members.len(), [list_h, list_h], |ui, index| {
            let Some(member) = app.session.worlds.members.get(index) else { return };
            let (profile, is_owner) = (member.profile, member.owner);
            let peer_cam = member_locate_camera(app, profile);
            let name = display_name(app, profile).to_owned();
            let full_label = if is_owner { format!("{name} · owner") } else { name.clone() };
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if owner && !is_owner {
                    button(app, ui, "Remove", "komaphone.world.remove", json!({"member":profile}), idle);
                }
                if let Some(camera) = peer_cam {
                    let loc = ui.small_button("Locate").on_hover_text("Fly to collaborator view");
                    let id_str = json!(profile);
                    remember(ui, &format!("world.member.locate.{}", id_str.as_str().unwrap_or("member")), &loc);
                    if loc.clicked() {
                        super::fly_to_peer_camera(app, &camera);
                    }
                }
                if is_owner {
                    ui.add(egui::Label::new("· owner").selectable(false));
                }
                let remaining = ui.available_width().max(1.0);
                let row_h = ui.spacing().interact_size.y;
                ui.allocate_ui_with_layout(vec2(remaining, row_h), Layout::left_to_right(Align::Center), |ui| {
                    let label_resp = ui.add(egui::Label::new(name).truncate().selectable(false)).on_hover_text(&full_label);
                    remember(ui, &format!("world.member.name.{}", profile.as_str()), &label_resp);
                });
            });
        });
    }
    if !owner {
        ui.add_space(4.0);
        button(app, ui, "Leave canvas", "komaphone.world.leave", json!({}), idle);
    }
}

pub(super) fn invitations_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, owner: bool) {
    let tokens = Tokens::get(ui.ctx());
    if !owner {
        ui.add(
            egui::Label::new(RichText::new("Only the canvas owner can invite new collaborators.").size(11.5).color(tokens.text_dim)).wrap().selectable(false),
        );
        return;
    }
    ui.add(egui::Label::new(RichText::new("Invite a collaborator").font(crate::theme::semibold(12.5)).color(tokens.text)).selectable(false));
    ui.horizontal_wrapped(|ui| {
        let selected = app.ui.world.invite_to.map_or("Choose a person", |id| display_name(app, id)).to_owned();
        craft_ui::ComboBox::from_id_salt("world-invite-person").selected_text(selected).show_ui(ui, |ui| {
            let excluded = app.session.worlds.account.as_ref().and_then(|account| person_index(&app.session.worlds.people, account.profile));
            let count = app.session.worlds.people.len().saturating_sub(usize::from(excluded.is_some()));
            list_rows(ui, "world-invite-people", 1, count, |ui, row| {
                if let Some(person) = app.session.worlds.people.get(directory_index(row, excluded)) {
                    ui.selectable_value(&mut app.ui.world.invite_to, Some(person.profile), &person.display_name);
                }
            });
        });
        if let Some(recipient) = app.ui.world.invite_to {
            button(app, ui, "Create invitation", "komaphone.world.invite", json!({"recipient":recipient}), idle);
        }
    });
    if let Some(invitation) = &app.session.worlds.invitation {
        ui.add_space(4.0);
        egui::Frame::NONE
            .fill(tokens.field)
            .stroke(Stroke::new(1.0, tokens.card_border))
            .corner_radius(CornerRadius::same(CONTROL_RADIUS))
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0));
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.add(
                    egui::Label::new(
                        RichText::new("This invitation is for the selected person. Share the code or link with them.").size(11.5).color(tokens.text_dim),
                    )
                    .wrap()
                    .selectable(false),
                );
                let short_code = invitation.get("short_code").and_then(|v| v.as_str()).map(format_short_invite_code);
                let endpoint = app.session.worlds.account.as_ref().map(|a| a.endpoint.as_str());
                ui.horizontal_wrapped(|ui| {
                    if let Some(code) = &short_code {
                        ui.add(egui::Label::new(RichText::new(code).font(crate::theme::mono(12.5)).strong().color(tokens.text)).selectable(true));
                        let copy_code = ui.add(matte_secondary_button(&tokens, "Copy code"));
                        remember(ui, "world.invitation.copyCode", &copy_code);
                        if copy_code.clicked() {
                            ui.ctx().copy_text(code.clone());
                        }
                        let join_link = build_komaphone_join_link(code, endpoint);
                        let copy_link = ui.add(matte_secondary_button(&tokens, "Copy link"));
                        remember(ui, "world.invitation.copyLink", &copy_link);
                        if copy_link.clicked() {
                            ui.ctx().copy_text(join_link);
                        }
                    }
                    let copy_json = ui.add(matte_secondary_button(&tokens, "Copy invitation"));
                    remember(ui, "world.invitation.copy", &copy_json);
                    if copy_json.clicked() {
                        ui.ctx().copy_text(invitation.to_string());
                    }
                });
            });
    }
}

pub(super) fn recovery_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    button(app, ui, "Load saved edits", "komaphone.world.recovery", json!({}), idle);
    ui.small("Conflicting or revoked edits remain saved on this account. Continuing new edits keeps these originals unchanged.");
    for item in &app.session.worlds.recovery {
        ui.label(format!("{} · canvas {}", item.reason, item.operation.canvas.as_str().get(..8).unwrap_or_default()));
        if ui.button("Copy this retained edit").clicked()
            && let Ok(value) = serde_json::to_string(item)
        {
            ui.ctx().copy_text(value);
        }
    }
    if let Some(after) = app.session.worlds.recovery_next {
        button(app, ui, "Next saved edits", "komaphone.world.recovery", json!({"after":after}), idle);
    }
    if let Some(canvas) = app.session.worlds.active.as_ref().map(|a| a.info.canvas)
        && app.session.worlds.recovery.iter().any(|r| r.operation.canvas == canvas && r.reason == "Conflict")
    {
        button(app, ui, "Keep originals and continue new edits", "komaphone.world.recovery.resume", json!({"canvas":canvas}), idle);
    }
}

fn review(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    let Some(review) = active.viewer.review.clone() else {
        ui.small("No review history for this canvas yet.");
        return;
    };
    let available = active.canonical.revision;
    let canvas_id = active.info.canvas;
    let has_full_history = active.canonical.has_full_history();
    let base_revision = active.canonical.base_revision();
    let loading_history = !has_full_history && app.session.worlds.world_history_loading(canvas_id);
    let unseen = active.canonical.unseen_change_count(review.reviewed_revision, review.viewer, app.ui.world.highlights.include_own);
    let caught_up = review.reviewed_revision >= available;
    ui.add(egui::Label::new(format!("First-visit baseline: revision {}", review.baseline_revision)).wrap());
    ui.add(egui::Label::new(format!("Last reviewed: revision {} (current: {available})", review.reviewed_revision)).wrap());
    ui.add(egui::Label::new(format!("{unseen} changes since your last review")).wrap());
    if let Some(interval) = review.interval {
        forget_rects(ui.ctx(), ["komaphone.world.review.begin", "komaphone.world.review.beginFull"]);
        let total = interval.total_revisions();
        let has_range = total > 0;
        if has_range && !has_full_history {
            if loading_history {
                forget_rects(ui.ctx(), ["world.review.loadHistory"]);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.add(egui::Label::new("Loading earlier history for review…").wrap());
                });
            } else {
                ui.add(egui::Label::new(format!("Earlier history before revision {base_revision} is not loaded yet.")).wrap());
                let retry = ui.add_enabled(idle, egui::Button::new("Load earlier history"));
                remember(ui, "world.review.loadHistory", &retry);
                if retry.clicked() && idle {
                    app.ui.world.history_backfill_key = None;
                    if let Err(error) = app.session.world_ensure_full_history(canvas_id) {
                        app.ui.world.message = Some(error.to_string());
                    }
                }
            }
        } else {
            forget_rects(ui.ctx(), ["world.review.loadHistory"]);
        }
        if has_range {
            // Keep slider + numeric value box inside the narrow right dock without clipping on the right.
            let remaining = interval.remaining_revisions();
            let max_speed = scene::shared::review::max_speed_for_revisions(total).max(interval.speed).min(scene::shared::review::MAX_PLAYBACK_SPEED);
            let slider_w = (ui.available_width() - 68.0).clamp(56.0, 142.0);
            ui.scope(|ui| {
                ui.spacing_mut().slider_width = slider_w;
                let speed_label = ui.label("Playback speed");
                let mut speed = interval.speed.clamp(scene::shared::review::MIN_PLAYBACK_SPEED, max_speed);
                let response = ui
                    .add_enabled(
                        has_full_history,
                        egui::Slider::new(&mut speed, scene::shared::review::MIN_PLAYBACK_SPEED..=max_speed)
                            .logarithmic(true)
                            .custom_formatter(|v, _| super::hud::format_speed(v))
                            .custom_parser(|s| s.trim().trim_end_matches(['x', 'X']).parse::<f64>().ok()),
                    )
                    .labelled_by(speed_label.id);
                remember(ui, "world.review.speed", &response);
                if response.changed() {
                    run(app, "komaphone.world.review.control", json!({"state":if interval.playing{"play"}else{"pause"},"speed":speed}));
                }
                let total_secs = scene::shared::review::estimated_duration_secs(total, interval.speed);
                let rem_secs = scene::shared::review::estimated_duration_secs(remaining, interval.speed);
                let total_label = super::hud::format_duration_short(total_secs);
                let rem_label = super::hud::format_duration_short(rem_secs);
                let hint = if remaining > 0 && remaining < total && rem_label != total_label {
                    format!("~{rem_label} left (~{total_label} total · max {})", super::hud::format_speed(max_speed))
                } else {
                    format!("~{total_label} total · max {}", super::hud::format_speed(max_speed))
                };
                ui.add(egui::Label::new(egui::RichText::new(hint).small()).wrap());
                let rev_label = ui.label("Revision");
                let mut position = interval.position;
                let response = ui
                    .add_enabled(has_full_history, egui::Slider::new(&mut position, interval.start_exclusive..=interval.end_inclusive))
                    .labelled_by(rev_label.id);
                remember(ui, "world.review.scrub", &response);
                if response.changed() {
                    run(app, "komaphone.world.review.scrub", json!({"revision":position}));
                }
            });
        } else {
            forget_rects(ui.ctx(), ["world.review.speed", "world.review.scrub"]);
            ui.add(egui::Label::new(egui::RichText::new("No changes in this review range (0/0). Exit review to resume drawing.").small()).wrap());
        }
        ui.horizontal_wrapped(|ui| {
            button(
                app,
                ui,
                if interval.playing { "Pause" } else { "Play" },
                "komaphone.world.review.control",
                json!({"state":if interval.playing{"pause"}else{"play"}}),
                idle && has_full_history && has_range,
            );
            button(app, ui, "Exit review", "komaphone.world.review.control", json!({"state":"cancel"}), idle);
        });
        let can_mark_seen = idle && review.reviewed_revision < interval.end_inclusive;
        button(app, ui, "Mark these changes seen", "komaphone.world.review.markSeen", json!({}), can_mark_seen);
        let full_replay = interval.start_exclusive == 0 && review.reviewed_revision > 0;
        let note = if full_replay && review.reviewed_revision >= interval.end_inclusive {
            format!(
                "Replaying full history (0 → {}). Your last-reviewed position stays at revision {}. Drawing resumes after you exit review.",
                interval.end_inclusive, review.reviewed_revision
            )
        } else if full_replay {
            format!(
                "Replaying full history (0 → {}). Exit review to keep last reviewed at revision {}, or mark seen to advance to {}.",
                interval.end_inclusive, review.reviewed_revision, interval.end_inclusive
            )
        } else {
            "New changes arriving during playback stay unseen. Drawing resumes after you exit review.".to_owned()
        };
        ui.add(egui::Label::new(egui::RichText::new(note).small()).wrap());
        super::review::show(app, ui, &interval);
    } else {
        forget_rects(ui.ctx(), ["world.review.loadHistory", "world.review.speed", "world.review.scrub", "komaphone.world.review.markSeen"]);
        button(app, ui, "Review new changes", "komaphone.world.review.begin", json!({}), idle && !caught_up);
        button(app, ui, "Replay full history (start → now)", "komaphone.world.review.beginFull", json!({}), idle && available > 0);
        if available == 0 {
            ui.add(egui::Label::new(egui::RichText::new("No changes on this canvas yet.").small()).wrap());
        } else if caught_up {
            ui.add(egui::Label::new(egui::RichText::new("You're caught up — no new changes since your last review.").small()).wrap());
        }
    }
}

fn tours(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    let camera = active.viewer.camera.clone();
    let world = active.display.clone();
    let tours = world.tours.values().collect::<Vec<_>>();
    let label = ui.add(egui::Label::new("Tour name").selectable(false));
    ui.add(egui::TextEdit::singleline(&mut app.ui.world.tour_name).desired_width(ui.available_width().max(120.0))).labelled_by(label.id);
    if ui.add_enabled(idle && app.ui.world.tour_stops.len() < 128, egui::Button::new("Add this view as a stop")).clicked() && !app.ui.world.unfinished() {
        let travel_ms = if app.ui.world.tour_stops.is_empty() { 0 } else { 1500 };
        app.ui.world.tour_stops.push(TourStop { camera, travel_ms, pause_ms: 1000, target: None });
    }
    ui.label(format!("{} draft stops", app.ui.world.tour_stops.len()));
    edit_tour_draft_stops(app, ui);
    let response =
        ui.add_enabled(idle && !app.ui.world.tour_stops.is_empty() && app.session.is_enabled("komaphone.world.tour.put"), egui::Button::new("Save tour"));
    remember(ui, "komaphone.world.tour.put", &response);
    if response.clicked() && !app.ui.world.unfinished() {
        let mut params = json!({"name":app.ui.world.tour_name,"stops":app.ui.world.tour_stops});
        if let Some((id, revision)) = app.ui.world.tour_edit {
            params["id"] = json!(id);
            params["expected_revision"] = json!(revision);
        }
        run(app, "komaphone.world.tour.put", params);
    }
    if ui.button("Start a new tour").clicked() {
        app.ui.world.tour_edit = None;
        app.ui.world.tour_stops.clear();
    }
    inline_rows(ui, 3, tours.len(), |ui, index| {
        let Some(tour) = tours.get(index) else { return };
        ui.push_id(tour.id.as_str(), |ui| {
            ui.add(egui::Label::new(&tour.name).truncate()).on_hover_text(&tour.name);
            ui.horizontal_wrapped(|ui| {
                button(app, ui, "Play", "komaphone.world.tour.play", json!({"id":tour.id}), idle);
                if ui.button("Edit stops").clicked() {
                    app.ui.world.tour_name = tour.name.clone();
                    app.ui.world.tour_stops = tour.stops.clone();
                    app.ui.world.tour_edit = Some((tour.id, tour.revision));
                }
                button(app, ui, "Remove", "komaphone.world.tour.remove", json!({"id":tour.id}), idle);
            });
            if tour.missing_stops(&world).is_ok_and(|missing| !missing.is_empty()) {
                ui.horizontal_wrapped(|ui| {
                    ui.small("Missing stop").on_hover_text("A tour destination is missing. Keep the route, or explicitly remove missing stops.");
                    button(app, ui, "Skip missing stops", "komaphone.world.tour.skipMissing", json!({"id":tour.id,"expected_revision":tour.revision}), idle);
                });
            }
        });
    });
    if let Some(playback) = app.session.worlds.tour_playback.clone() {
        if let Some(duration) = world.tours.get(&playback.tour).and_then(|tour| tour.duration_ms().ok()) {
            let mut elapsed = playback.elapsed_ms;
            let response = ui.add(egui::Slider::new(&mut elapsed, 0..=duration).text("Tour ms"));
            remember(ui, "world.tour.scrub", &response);
            if response.changed() {
                run(app, "komaphone.world.tour.control", json!({"state":"pause","elapsed_ms":elapsed}));
            }
        }
        ui.horizontal(|ui| {
            button(
                app,
                ui,
                if playback.playing { "Pause" } else { "Resume" },
                "komaphone.world.tour.control",
                json!({"state":if playback.playing{"pause"}else{"resume"}}),
                idle,
            );
            button(app, ui, "Cancel", "komaphone.world.tour.control", json!({"state":"cancel"}), idle);
        });
    }
}

fn edit_tour_draft_stops(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let mut remove = None;
    let mut reorder = None;
    for (index, stop) in app.ui.world.tour_stops.iter_mut().enumerate() {
        ui.push_id(index, |ui| {
            ui.label(format!("Stop {}", index + 1));
            ui.horizontal_wrapped(|ui| {
                ui.label("Travel ms");
                ui.add_enabled(index > 0, egui::DragValue::new(&mut stop.travel_ms).range(0..=120_000));
                ui.label("Pause ms");
                ui.add(egui::DragValue::new(&mut stop.pause_ms).range(0..=120_000));
                if ui.small_button("Remove").clicked() {
                    remove = Some(index);
                }
                if index > 0 && ui.small_button("Move up").clicked() {
                    reorder = Some((index, index - 1));
                }
            });
        });
    }
    if let Some((from, to)) = reorder
        && from < app.ui.world.tour_stops.len()
        && to < app.ui.world.tour_stops.len()
    {
        app.ui.world.tour_stops.swap(from, to);
        if let Some(first) = app.ui.world.tour_stops.first_mut() {
            first.travel_ms = 0;
        }
    }
    if let Some(index) = remove {
        app.ui.world.tour_stops.remove(index);
        if let Some(first) = app.ui.world.tour_stops.first_mut() {
            first.travel_ms = 0;
        }
    }
}

pub(super) fn restore_archive(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    ui.label("Create a private canvas from a saved archive folder.");
    let label = ui.add(egui::Label::new("Archive folder").selectable(false));
    let response = ui.add(egui::TextEdit::singleline(&mut app.ui.world.export_path).desired_width(ui.available_width().max(120.0))).labelled_by(label.id);
    remember(ui, "world.restore.path", &response);
    let busy = app.session.worlds.assets.export.as_ref().is_some_and(|status| status.busy);
    let ready = idle && !busy && !app.ui.world.export_path.trim().is_empty();
    button(app, ui, "Restore as a new private canvas", "komaphone.world.restore", json!({"path":app.ui.world.export_path}), ready);
    ui.small("The original stays unchanged. Historical credits come from the archive; invitations and account access are not transferred.");
    export_progress_and_error(app, ui, "Cancel", busy);
}

fn export_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    ui.label("PNG captures this view. Tours and archives use the latest synced revision.");
    let label = ui.add(egui::Label::new("Output path").selectable(false));
    let response = ui.add(egui::TextEdit::singleline(&mut app.ui.world.export_path).desired_width(ui.available_width().max(120.0))).labelled_by(label.id);
    remember(ui, "world.export.path", &response);
    ui.horizontal(|ui| {
        ui.label("Size");
        ui.add(egui::DragValue::new(&mut app.ui.world.export_width).range(1..=2048));
        ui.add(egui::DragValue::new(&mut app.ui.world.export_height).range(1..=2048));
    });
    ui.horizontal(|ui| {
        ui.label("Frames / sec");
        ui.add(egui::DragValue::new(&mut app.ui.world.export_fps).range(1..=24));
    });
    let world = app.session.worlds.active.as_ref().map(|active| active.canonical.clone());
    let routes = world.as_ref().map(|world| world.tours.values().collect::<Vec<_>>()).unwrap_or_default();
    let selected = routes.iter().find(|t| Some(t.id) == app.ui.world.export_tour).map_or("Choose a saved tour", |t| t.name.as_str());
    craft_ui::ComboBox::from_id_salt("world-export-tour").selected_text(selected).show_ui(ui, |ui| {
        list_rows(ui, "world-export-tour-list", 1, routes.len(), |ui, index| {
            if let Some(route) = routes.get(index) {
                ui.selectable_value(&mut app.ui.world.export_tour, Some(route.id), &route.name);
            }
        });
    });
    let busy = app.session.worlds.assets.export.as_ref().is_some_and(|status| status.busy);
    let ready = idle && !busy && !app.ui.world.export_path.trim().is_empty();
    ui.horizontal_wrapped(|ui| {
        for (label, format) in [("PNG view", "png"), ("Tour GIF", "gif"), ("Tour PNG frames", "sequence"), ("Editable archive", "archive")] {
            let mut params = json!({"format":format,"path":app.ui.world.export_path});
            if format != "archive" {
                params["width"] = json!(app.ui.world.export_width);
                params["height"] = json!(app.ui.world.export_height);
            }
            if format == "png" {
                params["elapsed_ms"] = json!(ui.input(|input| (input.time.max(0.0) * 1000.0) as u64));
            }
            if matches!(format, "gif" | "sequence") {
                params["tour"] = json!(app.ui.world.export_tour);
                params["fps"] = json!(app.ui.world.export_fps);
            }
            let response = ui.add_enabled(ready && (!matches!(format, "gif" | "sequence") || app.ui.world.export_tour.is_some()), egui::Button::new(label));
            remember(ui, &format!("world.export.{format}"), &response);
            if response.clicked() && !app.ui.world.unfinished() {
                run(app, "komaphone.world.export", params);
            }
        }
    });
    export_progress_and_error(app, ui, "Cancel export", busy);
}

fn export_progress_and_error(app: &mut PhotocraftApp, ui: &mut egui::Ui, cancel_label: &str, busy: bool) {
    if let Some(status) = &app.session.worlds.assets.export {
        ui.label(&status.message);
        if status.total > 0 {
            ui.add(egui::ProgressBar::new(status.completed as f32 / status.total as f32));
        }
    }
    if busy {
        button(app, ui, cancel_label, "komaphone.world.export.cancel", json!({}), true);
    }
    if let Some(error) = &app.session.worlds.assets.error {
        ui.colored_label(Tokens::get(ui.ctx()).danger, error);
    }
}

fn placed_media_section(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool, has_source_card: bool) {
    let world = app.session.worlds.active.as_ref().map(|active| active.canonical.clone());
    ui.label("Place game artwork without changing its original or credits.");
    if has_source_card {
        ui.small("Pending Gallery artwork is ready at the top of this panel.");
    } else if app.ui.world.source.is_some() {
        source_placement_controls(app, ui, idle);
    } else {
        ui.small("Open a result in Gallery and choose Place in a canvas.");
    }
    if !has_source_card && app.session.worlds.assets.prepared().is_some() {
        place_button(app, ui, "Place prepared result", "komaphone.world.remix.place", idle && !reviewing(app));
    }
    if app.session.worlds.copy_source.is_some() {
        place_button(app, ui, "Paste copied media here", "komaphone.world.remix.paste", idle && !reviewing(app));
    }
    let media = world.as_ref().map(|world| world.media.values().filter(|media| media.visible).collect::<Vec<_>>()).unwrap_or_default();
    inline_rows(ui, 2, media.len(), |ui, index| {
        let Some(item) = media.get(index) else { return };
        ui.push_id(item.media.id.as_str(), |ui| {
            let label = format!(
                "{} · {}",
                if item.media.frames.len() > 1 { "Animation" } else { "Drawing" },
                item.media.provenance.authors.iter().map(|c| c.label.as_str()).collect::<Vec<_>>().join(", ")
            );
            ui.add(egui::Label::new(&label).truncate()).on_hover_text(&label);
            button(app, ui, "Copy to another canvas", "komaphone.world.remix.copy", json!({"media":item.media.id}), idle);
        });
    });
    let strokes = world.as_ref().map(|world| world.strokes.values().filter(|stroke| stroke.visible).collect::<Vec<_>>()).unwrap_or_default();
    ui.label("Copy a stroke into your own editable layer");
    inline_rows(ui, 2, strokes.len(), |ui, index| {
        let Some(source) = strokes.get(index) else { return };
        let id = source.stroke.id;
        ui.label(format!("{} · stroke {}", credit_name(app, source.stroke.owner), id.as_str().get(..8).unwrap_or_default()));
        let response = ui.add_enabled(idle, egui::Button::new("Copy stroke"));
        remember(ui, &format!("world.stroke.copy.{}", id.as_str()), &response);
        if response.clicked() && !app.ui.world.unfinished() {
            run(app, "komaphone.world.stroke.copy", json!({"stroke":id}));
        }
    });
    if app.session.worlds.stroke_copy_source.is_some() {
        paste_stroke(app, ui, idle && !reviewing(app));
    }
}

fn paste_stroke(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some((source_world, source_id, credit)) = app.session.worlds.stroke_copy_source.as_ref() else { return };
    let Some(source) = source_world.strokes.get(source_id) else { return };
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    ui.small(format!("Copied artwork by {}. Open the destination canvas and paste here.", credit.label));
    let Some(first) = source.stroke.points.first().copied() else { return };
    let (mut low, mut high) = (first, first);
    for point in &source.stroke.points {
        low[0] = low[0].min(point[0]);
        low[1] = low[1].min(point[1]);
        high[0] = high[0].max(point[0]);
        high[1] = high[1].max(point[1]);
    }
    let camera = &active.viewer.camera;
    let span = (high[0] - low[0]).max(high[1] - low[1]).max(source.stroke.width);
    let scale = (300.0 / (span * camera.zoom)).min(1_000_000.0);
    let Ok(center) = scene::coordinates::center(camera).and_then(|point| scene::coordinates::local_at(&camera.region, point)) else { return };
    let offset = [center[0] - (low[0] + high[0]) * 0.5 * scale, center[1] - (low[1] + high[1]) * 0.5 * scale];
    button(app, ui, "Paste copied stroke here", "komaphone.world.stroke.paste", json!({"anchor":camera.region,"offset":offset,"scale":scale}), idle);
}

fn place_button(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, command: &str, idle: bool) {
    let Some(active) = app.session.worlds.active.as_ref() else { return };
    let camera = &active.viewer.camera;
    let size = 300.0 / camera.zoom;
    let frame = if command.ends_with(".paste") {
        app.session.worlds.copy_source.as_ref().and_then(|(_, m)| m.media.frames.first())
    } else {
        app.session.worlds.assets.prepared().and_then(|m| m.frames.first())
    };
    let ratio = frame.map_or(1.0, |frame| f64::from(frame.height) / f64::from(frame.width.max(1)));
    let height = size * ratio;
    let center = scene::coordinates::center(camera).and_then(|point| scene::coordinates::local_at(&camera.region, point));
    let params = match center {
        Ok([x, y]) => json!({"anchor":camera.region,"offset":[x-size/2.0,y-height/2.0],"width":size,"height":height}),
        Err(_) => return,
    };
    button(app, ui, label, command, params, idle);
}

pub(super) fn format_short_invite_code(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect();
    if cleaned.len() == 8
        && let (Some(left), Some(right)) = (cleaned.get(..4), cleaned.get(4..))
    {
        format!("{left}-{right}")
    } else {
        raw.trim().to_owned()
    }
}

pub(super) fn build_komaphone_join_link(code: &str, endpoint: Option<&str>) -> String {
    let base = format!("komaphone://join/{code}");
    match endpoint.map(str::trim).filter(|e| !e.is_empty()) {
        Some(ep) => format!("{base}?endpoint={}", crate::file_open::encode_uri_component_simple(ep)),
        None => base,
    }
}

#[cfg(test)]
mod tests {
    use super::{WorldDockTab, build_komaphone_join_link, credit_name, directory_index, format_short_invite_code, list_rows, person_index, right_dock};
    use crate::PhotocraftApp;
    use egui::{Pos2, Rect, vec2};
    use photocraft_engine::scene;

    fn test_account() -> photocraft_engine::worlds::Account {
        photocraft_engine::worlds::Account {
            endpoint: "http://127.0.0.1:41234".into(),
            profile: scene::OwnerId::new(&"1".repeat(32)).unwrap(),
            device: scene::shared::DeviceId::new(&"2".repeat(32)).unwrap(),
        }
    }

    #[test]
    fn archive_restore_is_visible_without_an_existing_canvas() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.studio_mode = true;
        app.session.worlds.account = Some(test_account());
        app.ui.world.active_drawer = WorldDockTab::World;
        super::super::set_right_dock_visible(&mut app, true);
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        for _ in 0..2 {
            ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))), ..Default::default() }, |ui| {
                right_dock(&mut app, ui);
            })
            .textures_delta
            .clear();
        }
        assert!(app.session.worlds.active.is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.section.restore").is_some());
    }

    #[test]
    fn right_dock_draw_tab_writes_f32_color_field_fill_id_and_hides_cleanly() {
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.studio_mode = true;
        app.ui.world.open = true;
        app.session.worlds.account = Some(test_account());
        app.ui.world.active_drawer = WorldDockTab::Draw;
        super::super::set_right_dock_visible(&mut app, true);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            right_dock(&mut app, ui);
        })
        .textures_delta
        .clear();

        let id = crate::panels::color_field_fill_id();
        assert!(ctx.data(|d| d.get_temp::<f32>(id)).is_some(), "expected f32 color_field_fill_id");
        assert!(ctx.data(|d| d.get_temp::<f64>(id)).is_none(), "unexpected f64 color_field_fill_id");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.dock.tab.draw").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.sidebar.toggle").is_some());

        super::super::set_right_dock_visible(&mut app, false);
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            right_dock(&mut app, ui);
        })
        .textures_delta
        .clear();
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.dock.tab.draw").is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.sidebar.toggle").is_none());
        assert_eq!(format_short_invite_code("abcd1234"), "ABCD-1234");
        assert_eq!(build_komaphone_join_link("ABCD-1234", None), "komaphone://join/ABCD-1234");
    }

    #[test]
    fn archive_credits_do_not_impersonate_live_directory_names() {
        use photocraft_engine::worlds::{Canvas, Viewer};
        use std::sync::Arc;
        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let source = scene::shared::WorldState::new(scene::CanvasId::new(&"2".repeat(32)).unwrap(), owner, "Source".into()).unwrap();
        let canvas = scene::CanvasId::new(&"3".repeat(32)).unwrap();
        let world = Arc::new(source.import_to(canvas, owner).unwrap());
        let alias = world.import_origin.as_ref().unwrap().actors[0].imported;
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.people = vec![
            scene::world_protocol::Person { profile: owner, display_name: "Live importer".into() },
            scene::world_protocol::Person { profile: alias, display_name: "A live account with the same ID".into() },
        ];
        app.session.worlds.people.sort_by_key(|person| person.profile);
        app.session.worlds.active = Some(Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world.name.clone(),
                initial_name: world.name.clone(),
                revision: 0,
                epoch: 1,
                updated_ms: 0,
                import_origin: world.import_origin.clone(),
            },
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(canvas), bookmarks: vec![], review: None, active_layer: 0, hidden_layers: 0 },
            notice: None,
        });
        assert_eq!(credit_name(&app, alias), "Archive author 11111111");
        assert_eq!(credit_name(&app, owner), "Live importer");
    }

    #[test]
    fn large_world_directory_only_builds_visible_controls() {
        let ctx = egui::Context::default();
        let mut visited = Vec::new();
        ctx.run_ui(egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(300.0, 600.0))), ..Default::default() }, |ui| {
            visited.clear();
            list_rows(ui, "world-large-directory-test", 1, 65_536, |ui, index| {
                visited.push(index);
                ui.label(format!("Canvas {index}"));
            });
        })
        .textures_delta
        .clear();
        assert!(!visited.is_empty());
        assert!(visited.len() < 32, "Only a bounded viewport should construct controls: {}", visited.len());
        assert_eq!(visited.first(), Some(&0));
        assert!(visited.windows(2).all(|pair| pair[1] == pair[0] + 1));
    }

    #[test]
    fn ordered_people_lookup_and_invitation_rows_keep_every_other_person() {
        let mut people = (1..=1000)
            .map(|number| scene::world_protocol::Person {
                profile: scene::OwnerId::new(&format!("{number:032x}")).unwrap(),
                display_name: format!("Person {number}"),
            })
            .collect::<Vec<_>>();
        for excluded in [0, 500, 999] {
            let profile = people[excluded].profile;
            assert_eq!(person_index(&people, profile), Some(excluded));
            let rows = (0..people.len() - 1).map(|row| directory_index(row, Some(excluded))).collect::<Vec<_>>();
            assert_eq!(rows, (0..people.len()).filter(|index| *index != excluded).collect::<Vec<_>>());
        }
        let profile = people[500].profile;
        people[500].display_name = "Updated name".into();
        assert_eq!(people[person_index(&people, profile).unwrap()].display_name, "Updated name");
        assert_eq!(person_index(&people, scene::OwnerId::new(&format!("{:032x}", 1001)).unwrap()), None);
        assert_eq!(directory_index(999, None), 999);
    }

    #[test]
    fn rsup03_caught_up_review_disables_begin_and_empty_interval_hides_degenerate_sliders() {
        use photocraft_engine::worlds::{Account, Canvas, Viewer};
        use scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, review::ReviewState};
        use std::sync::Arc;

        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let dev = DeviceId::new(&"2".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"3".repeat(32)).unwrap();
        let mut world = scene::shared::WorldState::new(canvas, owner, "RSUP03".into()).unwrap();
        world
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new(&"4".repeat(32)).unwrap(),
                    canvas,
                    author: owner,
                    device: dev,
                    sequence: 1,
                    authority_epoch: 1,
                    action: Edit::Rename { expected_revision: 0, name: "RSUP03 Renamed".into() },
                },
            })
            .unwrap();
        let world_arc = Arc::new(world);

        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: owner, device: dev });
        app.ui.world.open = true;

        let make_canvas = |rev_state: ReviewState| Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: world_arc.name.clone(),
                initial_name: world_arc.name.clone(),
                revision: world_arc.revision,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(&world_arc),
            display: Arc::clone(&world_arc),
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(canvas), bookmarks: vec![], review: Some(rev_state), active_layer: 0, hidden_layers: 0 },
            notice: None,
        };

        let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
            fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                walk(&cs.shape, &mut out);
            }
            out
        };

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);

        // 1. Caught-up (reviewed_revision == head == 1): displays reviewed_revision, shows caught-up copy, disables Review changes.
        let caught_up = ReviewState::first_visit(canvas, owner, 1).unwrap();
        app.session.worlds.active = Some(make_canvas(caught_up));
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            super::review(&mut app, ui, true);
        });
        out.textures_delta.clear();
        let texts = collect_texts(&out.shapes);
        assert!(texts.iter().any(|t| t.contains("Last reviewed: revision 1")), "must display reviewed_revision: {texts:?}");
        assert!(texts.iter().any(|t| t.contains("caught up")), "must display caught-up message: {texts:?}");
        assert!(app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.is_none());

        // Clicking the disabled Review changes button must NOT enter a 0/0 interval.
        let btn_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.begin").expect("review begin button rect");
        let mut click_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(btn_rect.center()),
                    egui::Event::PointerButton {
                        pos: btn_rect.center(),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: btn_rect.center(),
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| super::review(&mut app, ui, true),
        );
        click_out.textures_delta.clear();
        assert!(app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.is_none(), "caught-up button must remain disabled");

        // 2. Defensively handle an active 0/0 interval: no degenerate speed/scrub sliders, clear empty-range notice.
        let mut empty_iv = ReviewState::first_visit(canvas, owner, 1).unwrap();
        empty_iv.begin(1).unwrap();
        app.session.worlds.active = Some(make_canvas(empty_iv));
        let mut out_empty = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            super::review(&mut app, ui, true);
        });
        out_empty.textures_delta.clear();
        let texts_empty = collect_texts(&out_empty.shapes);
        assert!(texts_empty.iter().any(|t| t.contains("No changes in this review range")), "0/0 interval must render empty-range notice: {texts_empty:?}");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.review.scrub").is_none(), "0/0 interval must not render degenerate scrub slider");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.review.speed").is_none(), "0/0 interval must not render speed slider");

        // 3. Unreviewed canvas (reviewed_revision == 0 < head == 1): no caught-up message and normal review sliders work.
        let mut unreviewed = ReviewState::first_visit(canvas, owner, 0).unwrap();
        app.session.worlds.active = Some(make_canvas(unreviewed.clone()));
        let mut out_unrev = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            super::review(&mut app, ui, true);
        });
        out_unrev.textures_delta.clear();
        let texts_unrev = collect_texts(&out_unrev.shapes);
        assert!(!texts_unrev.iter().any(|t| t.contains("caught up")), "unreviewed canvas must not show caught-up message");
        unreviewed.begin(1).unwrap();
        app.session.worlds.active = Some(make_canvas(unreviewed));
        let mut out_active = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            super::review(&mut app, ui, true);
        });
        out_active.textures_delta.clear();
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.review.scrub").is_some(), "unreviewed active review must render scrub slider");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.review.speed").is_some(), "unreviewed active review must render speed slider");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn rsup04_review_panel_exposes_full_history_replay_and_preserves_watermark_in_shared_and_local() {
        use photocraft_engine::worlds::{Account, Canvas, Viewer, WorldMode};
        use scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, review::ReviewState};
        use std::sync::Arc;

        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let dev = DeviceId::new(&"2".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"3".repeat(32)).unwrap();
        let mut world = scene::shared::WorldState::new(canvas, owner, "RSUP04 Canvas".into()).unwrap();
        for rev in 1..=10u64 {
            let stroke = scene::Stroke {
                id: scene::StrokeId::new(&format!("{:032x}", 100 + rev)).unwrap(),
                canvas,
                owner,
                revision: 0,
                anchor: scene::RegionKey::default(),
                points: vec![[rev as f64 * 12.0, 0.0], [rev as f64 * 12.0 + 40.0, 40.0]],
                width: 6.0,
                color: scene::Srgba { rgba: [0.2, 0.4, 0.8, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            };
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&format!("{:032x}", 200 + rev)).unwrap(),
                        canvas,
                        author: owner,
                        device: dev,
                        sequence: rev,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        let world_arc = Arc::new(world);
        let empty_world = Arc::new(scene::shared::WorldState::new(canvas, owner, "Empty Canvas".into()).unwrap());

        let tmp = tempfile::tempdir().unwrap();
        let mut session = photocraft_engine::Session::new();
        session.enable_worlds(tmp.path().join("rsup04_ui.db"), Default::default()).unwrap();
        session.enable_local_worlds(tmp.path().join("rsup04_local")).unwrap();
        session.worlds.account = Some(Account { endpoint: "https://example.invalid".into(), profile: owner, device: dev });
        session.worlds.local_account = Some(Account { endpoint: "local://device".into(), profile: owner, device: dev });

        let mut app = PhotocraftApp::new(session, crate::Services::default());
        app.ui.world.open = true;

        let make_canvas = |w: &Arc<scene::shared::WorldState>, rev_state: ReviewState| Canvas {
            info: scene::world_protocol::CanvasSummary {
                canvas,
                owner,
                name: w.name.clone(),
                initial_name: w.name.clone(),
                revision: w.revision,
                epoch: 1,
                updated_ms: 0,
                import_origin: None,
            },
            canonical: Arc::clone(w),
            display: Arc::clone(w),
            pending: 0,
            viewer: Viewer { camera: scene::coordinates::home(canvas), bookmarks: vec![], review: Some(rev_state), active_layer: 0, hidden_layers: 0 },
            notice: None,
        };

        let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
            fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                walk(&cs.shape, &mut out);
            }
            out
        };

        let dock_screen = Rect::from_min_size(Pos2::ZERO, vec2(super::RIGHT_DOCK_WIDTH - 24.0, 600.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);

        let click = |ctx: &egui::Context, app: &mut PhotocraftApp, pos: Pos2| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(dock_screen),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
                    ],
                    ..Default::default()
                },
                |ui| super::review(app, ui, true),
            );
            out.textures_delta.clear();
        };

        // 1. Shared mode, caught up (reviewed_revision == 10, head == 10):
        //    - Shows both "Review new changes" (disabled) and "Replay full history (start → now)" (enabled) unclipped inside dock width.
        //    - Clicking "Replay full history (start → now)" enters 0 -> 10 while keeping reviewed_revision == 10.
        app.session.worlds.mode = WorldMode::Shared;
        app.session.worlds.active = Some(make_canvas(&world_arc, ReviewState::first_visit(canvas, owner, 10).unwrap()));
        let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(dock_screen), ..Default::default() }, |ui| {
            super::review(&mut app, ui, true);
        });
        out.textures_delta.clear();
        let texts = collect_texts(&out.shapes);
        assert!(texts.iter().any(|t| t == "Review new changes"), "expected updated label: {texts:?}");
        assert!(texts.iter().any(|t| t == "Replay full history (start → now)"), "expected full-history replay label: {texts:?}");
        let new_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.begin").expect("review.begin rect");
        let full_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.beginFull").expect("review.beginFull rect");
        assert!(dock_screen.expand(0.5).contains_rect(new_rect), "Review new changes clipped: {new_rect:?} vs {dock_screen:?}");
        assert!(dock_screen.expand(0.5).contains_rect(full_rect), "Replay full history clipped: {full_rect:?} vs {dock_screen:?}");

        // Disabled "Review new changes" does nothing.
        click(&ctx, &mut app, new_rect.center());
        assert!(app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.is_none());

        // Enabled "Replay full history (start → now)" starts 0 -> 10 replay keeping watermark == 10.
        click(&ctx, &mut app, full_rect.center());
        {
            let rev = app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
            let iv = rev.interval.as_ref().expect("full replay interval");
            assert_eq!((iv.start_exclusive, iv.end_inclusive, iv.position), (0, 10, 0));
            assert_eq!(rev.reviewed_revision, 10);
        }

        // During caught-up full-history replay, Mark seen is disabled and leaves watermark intact.
        let mut out_playing = ctx.run_ui(egui::RawInput { screen_rect: Some(dock_screen), ..Default::default() }, |ui| {
            super::review(&mut app, ui, true);
        });
        out_playing.textures_delta.clear();
        let mark_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.markSeen").expect("markSeen rect");
        click(&ctx, &mut app, mark_rect.center());
        {
            let rev = app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
            assert!(rev.interval.is_some(), "disabled markSeen must not close caught-up full replay");
            assert_eq!(rev.reviewed_revision, 10);
        }

        // 2. Partially reviewed (reviewed_revision == 5, head == 10):
        //    - Start full replay -> 0 -> 10, watermark stays 5.
        //    - Mark seen is enabled and advances watermark monotonically to 10.
        let mut partial = ReviewState::first_visit(canvas, owner, 0).unwrap();
        partial.begin(5).unwrap();
        partial.mark_seen(5).unwrap();
        app.session.worlds.active = Some(make_canvas(&world_arc, partial));
        ctx.run_ui(egui::RawInput { screen_rect: Some(dock_screen), ..Default::default() }, |ui| super::review(&mut app, ui, true)).textures_delta.clear();
        let full_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.beginFull").expect("beginFull rect");
        click(&ctx, &mut app, full_rect.center());
        assert_eq!(app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().reviewed_revision, 5);
        ctx.run_ui(egui::RawInput { screen_rect: Some(dock_screen), ..Default::default() }, |ui| super::review(&mut app, ui, true)).textures_delta.clear();
        let mark_rect = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.markSeen").expect("markSeen rect");
        click(&ctx, &mut app, mark_rect.center());
        {
            let rev = app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
            assert!(rev.interval.is_none());
            assert_eq!(rev.reviewed_revision, 10);
        }

        // 3. Empty canvas (available == 0): both Review new changes and Replay full history are disabled.
        app.session.worlds.active = Some(make_canvas(&empty_world, ReviewState::first_visit(canvas, owner, 0).unwrap()));
        ctx.run_ui(egui::RawInput { screen_rect: Some(dock_screen), ..Default::default() }, |ui| super::review(&mut app, ui, true)).textures_delta.clear();
        let empty_full = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.beginFull").expect("empty beginFull rect");
        click(&ctx, &mut app, empty_full.center());
        assert!(app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap().interval.is_none());

        // 4. Local canvas mode: caught-up full-history replay also works identically.
        app.session.worlds.mode = WorldMode::Local;
        app.session.worlds.active = Some(make_canvas(&world_arc, ReviewState::first_visit(canvas, owner, 10).unwrap()));
        ctx.run_ui(egui::RawInput { screen_rect: Some(dock_screen), ..Default::default() }, |ui| super::review(&mut app, ui, true)).textures_delta.clear();
        let local_full = crate::komaphone_workspace::control_rect(&ctx, "komaphone.world.review.beginFull").expect("local beginFull rect");
        click(&ctx, &mut app, local_full.center());
        {
            let rev = app.session.worlds.active.as_ref().unwrap().viewer.review.as_ref().unwrap();
            let iv = rev.interval.as_ref().expect("local full replay interval");
            assert_eq!((iv.start_exclusive, iv.end_inclusive, iv.position), (0, 10, 0));
            assert_eq!(rev.reviewed_revision, 10);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "renders RSUP-04 1280x720 wgpu PNG when RSUP04_SCREENSHOT_PATH is set"]
    fn rsup04_capture_review_panel_wgpu_1280x720() {
        use photocraft_engine::worlds::{Account, Canvas, Viewer};
        use scene::shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, review::ReviewState};
        use std::sync::Arc;

        let out_path = std::env::var_os("RSUP04_SCREENSHOT_PATH").expect("set RSUP04_SCREENSHOT_PATH");
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("rsup04_shot.db");

        let owner = scene::OwnerId::new(&"1".repeat(32)).unwrap();
        let dev = DeviceId::new(&"2".repeat(32)).unwrap();
        let canvas = scene::CanvasId::new(&"3".repeat(32)).unwrap();
        let mut world = scene::shared::WorldState::new(canvas, owner, "Weekend Mural".into()).unwrap();
        let strokes_spec: &[(&[[f64; 2]], [f32; 4], f64)] = &[
            (&[[-260.0, 80.0], [-140.0, -70.0], [20.0, 60.0], [190.0, -90.0]], [0.18, 0.48, 0.82, 1.0], 18.0),
            (&[[-200.0, -110.0], [-40.0, 95.0], [150.0, 40.0], [240.0, -30.0]], [0.88, 0.36, 0.24, 1.0], 14.0),
            (&[[-120.0, 120.0], [10.0, -120.0], [160.0, 110.0]], [0.22, 0.68, 0.46, 1.0], 16.0),
            (&[[-240.0, -20.0], [-80.0, -40.0], [90.0, 10.0], [210.0, 75.0]], [0.92, 0.72, 0.22, 1.0], 12.0),
        ];
        for (idx, (pts, rgba, width)) in strokes_spec.iter().enumerate() {
            let rev = (idx + 1) as u64;
            let stroke = scene::Stroke {
                id: scene::StrokeId::new(&format!("{:032x}", 500 + rev)).unwrap(),
                canvas,
                owner,
                revision: 0,
                anchor: scene::RegionKey::default(),
                points: pts.to_vec(),
                width: *width,
                color: scene::Srgba { rgba: *rgba },
                erase: false,
                brush: None,
                samples: None,
                layer: 0,
                preserve_alpha: false,
            };
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&format!("{:032x}", 600 + rev)).unwrap(),
                        canvas,
                        author: owner,
                        device: dev,
                        sequence: rev,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        let world_arc = Arc::new(world);

        let mut render_options = eframe::egui_wgpu::RendererOptions::PREDICTABLE;
        render_options.predictable_texture_filtering = true;
        let size = vec2(1280.0, 720.0);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(size)
            .with_pixels_per_point(1.0)
            .with_step_dt(1.0 / 60.0)
            .with_max_steps(64)
            .with_render_options(render_options)
            .wgpu()
            .build_eframe(move |cc| {
                let mut session = photocraft_engine::Session::new();
                session.enable_worlds(db_path, Default::default()).unwrap();
                session.worlds.account = Some(Account { endpoint: "https://komaphone.tedsoftware.org".into(), profile: owner, device: dev });
                session.worlds.active = Some(Canvas {
                    info: scene::world_protocol::CanvasSummary {
                        canvas,
                        owner,
                        name: world_arc.name.clone(),
                        initial_name: world_arc.name.clone(),
                        revision: world_arc.revision,
                        epoch: 1,
                        updated_ms: 0,
                        import_origin: None,
                    },
                    canonical: Arc::clone(&world_arc),
                    display: Arc::clone(&world_arc),
                    pending: 0,
                    viewer: Viewer {
                        camera: scene::coordinates::home(canvas),
                        bookmarks: vec![scene::Bookmark { name: "Main Arch".into(), camera: scene::coordinates::home(canvas) }],
                        review: Some(ReviewState::first_visit(canvas, owner, world_arc.revision).unwrap()),
                        active_layer: 0,
                        hidden_layers: 0,
                    },
                    notice: None,
                });
                let mut app = PhotocraftApp::new(session, crate::Services::default());
                app.ui.komaphone.enabled = true;
                app.ui.komaphone.home_open = false;
                app.ui.komaphone.studio_mode = true;
                app.ui.komaphone.home_gallery_requested = true;
                app.custom_titlebar = true;
                app.ui.theme = crate::theme::ThemeKind::ProMedium;
                app.ui.world.open = true;
                app.ui.world.sidebar_collapsed = false;
                app.ui.world.active_drawer = WorldDockTab::World;
                PhotocraftApp::setup_context(&cc.egui_ctx, app.ui.theme);
                if let Some(rs) = cc.wgpu_render_state.as_ref() {
                    app.set_wgpu(rs.clone());
                }
                app
            });
        harness.run_steps(8);

        // Expand the "Since you were away" section in the right dock so both RSUP-04 buttons are visible.
        let header_rect = crate::komaphone_workspace::control_rect(&harness.ctx, "world.section.review").expect("world.section.review");
        let pos = header_rect.center();
        harness.event(egui::Event::PointerMoved(pos));
        harness.event(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE });
        harness.step();
        harness.event(egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE });
        harness.event(egui::Event::PointerGone);
        harness.run_steps(10);

        // Wait briefly for the tile renderer to settle and clear any offline-worker notice toast.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            harness.step();
            if !harness.state().world_render.preparing && harness.state().world_render.rendered_revision.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        harness.state_mut().ui.world.message = None;
        harness.state_mut().session.worlds.error = None;
        harness.run_steps(6);

        let viewport = Rect::from_min_size(Pos2::ZERO, size);
        let new_rect = crate::komaphone_workspace::control_rect(&harness.ctx, "komaphone.world.review.begin").expect("Review new changes rect");
        let full_rect = crate::komaphone_workspace::control_rect(&harness.ctx, "komaphone.world.review.beginFull").expect("Replay full history rect");
        assert!(viewport.contains_rect(new_rect), "Review new changes clipped: {new_rect:?}");
        assert!(viewport.contains_rect(full_rect), "Replay full history clipped: {full_rect:?}");
        assert!(full_rect.right() <= size.x - 10.0, "Replay full history touches scrollbar/edge: {full_rect:?}");

        let img = harness.render().expect("wgpu offscreen render");
        img.save(out_path).expect("save RSUP-04 screenshot");
    }
}
