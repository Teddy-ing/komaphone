//! Reusable Krita-style stacked right dock for Komaphone.
//!
//! Layout (top to bottom):
//! 1. **Color** pane (`Color | Swatches` toggle, Wheel/Cube toggle, compact Color Wheel or
//!    PhotoCraft color field, slim vertical 20-entry Recent Colors strip with vector `⊘` clear
//!    button, and optional hex/RGB readout).
//! 2. **Draggable horizontal split handle** (`dock.split.0`).
//! 3. **Layers** pane (caller-supplied body: PhotoCraft Layers in Solo/Party Studio, or the
//!    8-layer shared stack in Shared Canvas).
//! 4. **Draggable horizontal split handle** (`dock.split.1`).
//! 5. **Brush Presets** pane (header with favorite/tags/visible Reset action, pinned top search
//!    bar with vector `×` clear button + category/tag filter dropdown, hairline divider, and
//!    virtualized 3-column scrollable thumbnail grid reusing [`brush_preview`] with on-tile
//!    modified badges and clean top-scroll clipping).
//!
//! Zero nested `ScrollArea`s are created: each pane receives a fixed clipped rectangle.

use std::f32::consts::{FRAC_PI_2, TAU};

use egui::scroll_area::ScrollBarVisibility;
use egui::{
    Align, Color32, CornerRadius, CursorIcon, FontId, Id, Layout, Margin, Popup, PopupCloseBehavior, Pos2, Rect, RectAlign, Response, RichText, Role, Sense,
    Shape, Stroke, StrokeKind, Ui, UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};
use photocraft_paint::BrushPreset;

use crate::brush_panel::full_uv;
use crate::color_panel_ui::rgb32;
use crate::komaphone_presets::{DockSplits, MAX_TAG_CHARS, PresetFilter, PresetOverride, filter_options, reset_all_overrides, reset_preset, select_preset};
use crate::komaphone_quick_wheel::{QuickWheelTarget, RECENT_COLOR_LIMIT, apply_foreground_color, clear_recent_colors, colors_close, record_recent_color};
use crate::komaphone_studio::{ButtonState, attach_tooltip, paint_segment, rgb_to_bytes, studio_hex_rgb_readout};
use crate::komaphone_workspace::{forget_rect, forget_rects, hides_blender_ui, is_blender_preset, remember, remember_rect};
use crate::state::ColorPanelMode;
use crate::theme::{self, Tokens, composite_over, contrast_ratio, mix_color};
use crate::{PhotocraftApp, brush_preview, icons, panels, widgets};

/// Shared default right-dock width across Solo/Party Studio and Shared Canvas.
pub const DEFAULT_DOCK_WIDTH: f32 = 270.0;
/// Target column count for the stacked right-dock Brush Presets grid (`RSUP-11`).
pub const PRESET_GRID_COLS: usize = 3;
/// Height of each draggable horizontal split handle between stacked panes.
pub const SPLIT_HANDLE_HEIGHT: f32 = 10.0;

const MIN_COLOR_HEIGHT: f32 = 128.0;
const MIN_STUDIO_LAYERS_HEIGHT: f32 = 176.0;
const MIN_WORLD_LAYERS_HEIGHT: f32 = 128.0;
const MIN_BRUSHES_HEIGHT: f32 = 116.0;

const PANE_HEADER_H: f32 = 22.0;
const HEX_ROW_MIN_PANE_H: f32 = 166.0;
const HEX_ROW_RESERVE: f32 = 28.0;
const RECENT_STRIP_W: f32 = 20.0;
const RECENT_STRIP_GAP: f32 = 4.0;
const CLEAR_BTN_SIDE: f32 = 18.0;
const RECENT_SWATCH_MIN_H: f32 = 10.0;
const RECENT_SWATCH_MAX_H: f32 = 14.0;

const PRESET_MIN_CELL_W: f32 = 64.0;
const PRESET_CELL_H: f32 = 54.0;
const PRESET_GRID_GAP: f32 = 4.0;
const PRESET_SCROLL_GUTTER: f32 = 8.0;
const FILTER_ROW_H: f32 = 22.0;
const SEARCH_ROW_H: f32 = 22.0;
const HEADER_ICON_SIDE: f32 = 20.0;
const CONTROL_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;

const STATIC_DOCK_IDS: &[&str] = &[
    "studio.sidebar.color",
    "studio.sidebar.swatches",
    "studio.sidebar.colorMode",
    "dock.split.0",
    "dock.split.1",
    "dock.recent.clear",
    "dock.presets.filter",
    "dock.presets.search",
    "dock.presets.search.clear",
    "dock.presets.favorite",
    "dock.presets.tagMenu",
    "dock.presets.reset",
    "dock.presets.resetAll",
];

/// Workspace embedding the shared stacked dock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockHost {
    Studio,
    World,
}

impl DockHost {
    fn target(self) -> QuickWheelTarget {
        match self {
            Self::Studio => QuickWheelTarget::Document,
            Self::World => QuickWheelTarget::World,
        }
    }

    fn min_layers_height(self) -> f32 {
        match self {
            Self::Studio => MIN_STUDIO_LAYERS_HEIGHT,
            Self::World => MIN_WORLD_LAYERS_HEIGHT,
        }
    }
}

/// Switches a fresh Komaphone session (with no saved `colorPanel` preference) to the
/// Krita-style Color Wheel once without affecting the `Advanced` workspace default.
pub(crate) fn default_color_wheel_if_unset(app: &mut PhotocraftApp) {
    if !hides_blender_ui(app) || app.ui.komaphone.dock.color_mode_initialized {
        return;
    }
    app.ui.komaphone.dock.color_mode_initialized = true;
    if app.session.prefs().color_panel.is_null() && app.ui.color_panel.mode == ColorPanelMode::HueCube {
        app.ui.color_panel.mode = ColorPanelMode::ColorWheel;
    }
}

/// Records the final picked foreground color into `recent_colors` once the pointer is released
/// after interacting with the dock's Color or Swatches pane (avoiding mid-drag flooding).
pub(crate) fn flush_pending_recent_color(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if app.ui.komaphone.dock.color_pick_dirty && !ctx.input(|i| i.pointer.any_down()) {
        app.ui.komaphone.dock.color_pick_dirty = false;
        let fg = app.session.tools.foreground;
        record_recent_color(&mut app.ui.komaphone.quick_wheel, [fg[0], fg[1], fg[2]]);
    }
}

/// Clears all tracked automation rectangles owned by the stacked right dock.
pub fn forget_controls(ctx: &egui::Context) {
    forget_rects(ctx, STATIC_DOCK_IDS.iter().copied());
    for i in 0..RECENT_COLOR_LIMIT {
        forget_rect(ctx, &format!("dock.recent.{i}"));
    }
}

/// Clears all tracked automation rectangles for preset tiles no longer rendered.
pub fn forget_preset_rects(ctx: &egui::Context, presets: &[BrushPreset]) {
    for preset in presets {
        forget_rect(ctx, &format!("dock.preset.{}", preset.name));
    }
}

/// Renders the shared 3-pane stacked right dock filling `ui.available_rect_before_wrap()`.
pub fn show_stacked_dock(app: &mut PhotocraftApp, ui: &mut Ui, host: DockHost, draw_layers: impl FnOnce(&mut PhotocraftApp, &mut Ui)) {
    default_color_wheel_if_unset(app);
    let tokens = Tokens::get(ui.ctx());
    let default_spacing_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 0.0;
    let avail = ui.available_rect_before_wrap();
    let width = avail.width().max(120.0);
    let total_avail_h = if avail.height().is_finite() { avail.height().max(0.0) } else { 560.0 };
    let handles_h = SPLIT_HANDLE_HEIGHT * 2.0;
    let panes_h = (total_avail_h - handles_h).max(0.0);
    let mins = [MIN_COLOR_HEIGHT, host.min_layers_height(), MIN_BRUSHES_HEIGHT];
    let heights = app.ui.komaphone.dock.splits.resolve_heights(panes_h, mins);

    // 1. Color pane (top)
    let (color_slot, _) = ui.allocate_exact_size(vec2(width, heights[0]), Sense::hover());
    {
        let mut child = ui.new_child(UiBuilder::new().id_salt(("koma-dock-color", host as u8)).max_rect(color_slot).layout(Layout::top_down(Align::Min)));
        child.spacing_mut().item_spacing.y = default_spacing_y;
        child.set_clip_rect(child.clip_rect().intersect(color_slot));
        color_pane(app, &mut child, host, &tokens);
    }

    // Split handle 0 (Color <-> Layers)
    let dy0 = split_handle(ui, 0, width, "Resize Color and Layers panes", &tokens);

    // 2. Layers pane (middle)
    let (layers_slot, _) = ui.allocate_exact_size(vec2(width, heights[1]), Sense::hover());
    {
        // `widgets::panel_footer` extends `body_margin(pro).bottom` below its allocated rect.
        let footer_pad = if host == DockHost::Studio { f32::from(widgets::body_margin(tokens.pro).bottom) } else { 0.0 };
        let inner_rect = Rect::from_min_max(layers_slot.min, pos2(layers_slot.max.x, (layers_slot.max.y - footer_pad).max(layers_slot.min.y)));
        let mut child = ui.new_child(UiBuilder::new().id_salt(("koma-dock-layers", host as u8)).max_rect(inner_rect).layout(Layout::top_down(Align::Min)));
        child.spacing_mut().item_spacing.y = default_spacing_y;
        child.set_clip_rect(child.clip_rect().intersect(layers_slot));
        draw_layers(app, &mut child);
    }

    // Split handle 1 (Layers <-> Brush Presets)
    let dy1 = split_handle(ui, 1, width, "Resize Layers and Brush Presets panes", &tokens);

    // 3. Brush Presets pane (bottom)
    let remaining_h = (avail.bottom() - ui.cursor().top()).max(heights[2]).min(panes_h);
    let (brushes_slot, _) = ui.allocate_exact_size(vec2(width, remaining_h.max(0.0)), Sense::hover());
    {
        let mut child = ui.new_child(UiBuilder::new().id_salt(("koma-dock-brushes", host as u8)).max_rect(brushes_slot).layout(Layout::top_down(Align::Min)));
        child.spacing_mut().item_spacing.y = default_spacing_y;
        child.set_clip_rect(child.clip_rect().intersect(brushes_slot));
        presets_pane(app, &mut child, &tokens);
    }

    ui.spacing_mut().item_spacing.y = default_spacing_y;
    if panes_h > 0.0 {
        let mut splits = app.ui.komaphone.dock.splits;
        if apply_split_drag(&mut splits, panes_h, heights, mins, dy0, dy1) {
            app.ui.komaphone.dock.splits = splits.sanitized();
        }
    }
}

#[derive(Clone, Copy)]
enum SplitEvent {
    None,
    Drag(f32),
    Reset,
}

fn split_handle(ui: &mut Ui, index: usize, width: f32, label: &str, tokens: &Tokens) -> SplitEvent {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, SPLIT_HANDLE_HEIGHT), Sense::click_and_drag());
    let resp = resp.on_hover_cursor(CursorIcon::ResizeVertical);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    remember(ui, if index == 0 { "dock.split.0" } else { "dock.split.1" }, &resp);
    let resp = resp.on_hover_text("Drag to resize panes (double-click to reset)");
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let line_color = if resp.dragged() {
            tokens.accent
        } else if resp.hovered() || resp.has_focus() {
            tokens.field_border
        } else {
            tokens.separator
        };
        let cy = rect.center().y.round() + 0.5;
        p.hline(rect.x_range(), cy, Stroke::new(1.0, line_color));
        let dot_color = if resp.dragged() {
            tokens.accent
        } else if resp.hovered() {
            tokens.text
        } else {
            tokens.text_faint
        };
        let cx = rect.center().x;
        for step in -2..=2 {
            let dot = Rect::from_center_size(pos2(cx + (step as f32) * 5.0, rect.center().y), vec2(2.0, 2.0));
            p.rect_filled(dot, CornerRadius::same(1), dot_color);
        }
    }
    if resp.double_clicked() {
        SplitEvent::Reset
    } else if resp.dragged() {
        let dy = resp.drag_delta().y;
        if dy.is_finite() && dy.abs() > 0.01 { SplitEvent::Drag(dy) } else { SplitEvent::None }
    } else {
        SplitEvent::None
    }
}

fn apply_split_drag(splits: &mut DockSplits, total_h: f32, heights: [f32; 3], mins: [f32; 3], ev0: SplitEvent, ev1: SplitEvent) -> bool {
    if matches!(ev0, SplitEvent::Reset) || matches!(ev1, SplitEvent::Reset) {
        *splits = DockSplits::default();
        return true;
    }
    let min_sum = mins[0] + mins[1] + mins[2];
    let [m0, m1, m2] = if min_sum > total_h && min_sum > 0.0 {
        let s = total_h / min_sum;
        [mins[0] * s, mins[1] * s, mins[2] * s]
    } else {
        mins
    };
    if let SplitEvent::Drag(dy) = ev0 {
        let pair = heights[0] + heights[1];
        let next0 = (heights[0] + dy).clamp(m0, (pair - m1).max(m0));
        let next1 = (pair - next0).max(m1);
        splits.color = next0 / total_h;
        splits.layers = next1 / total_h;
        return true;
    }
    if let SplitEvent::Drag(dy) = ev1 {
        let pair = heights[1] + heights[2];
        let next1 = (heights[1] + dy).clamp(m1, (pair - m2).max(m1));
        splits.color = heights[0] / total_h;
        splits.layers = next1 / total_h;
        return true;
    }
    false
}

// ------------------------------------------------------------------ 1. Color pane

fn color_pane(app: &mut PhotocraftApp, ui: &mut Ui, host: DockHost, tokens: &Tokens) {
    ui.spacing_mut().item_spacing.y = 3.0;
    let pane_h = ui.available_height();
    color_pane_header(app, ui, tokens);

    let fg_before = app.session.tools.foreground;
    let bg_before = app.session.tools.background;
    let mut recent_handled = false;

    if app.ui.komaphone.studio_swatches_tab {
        forget_rect(ui.ctx(), "dock.recent.clear");
        for i in 0..RECENT_COLOR_LIMIT {
            forget_rect(ui.ctx(), &format!("dock.recent.{i}"));
        }
        let slot_h = ui.available_height().max(40.0);
        let slot_w = ui.available_width().max(40.0);
        let (slot, _) = ui.allocate_exact_size(vec2(slot_w, slot_h), Sense::hover());
        let mut child = ui.new_child(UiBuilder::new().max_rect(slot).layout(Layout::top_down(Align::Min)));
        child.set_clip_rect(child.clip_rect().intersect(slot));
        panels::swatches_ui::panel(app, &mut child);
    } else {
        let is_wheel = app.ui.color_panel.mode == ColorPanelMode::ColorWheel;
        let is_cube = matches!(app.ui.color_panel.mode, ColorPanelMode::HueCube | ColorPanelMode::BrightnessCube);
        let show_hex = (is_wheel || is_cube) && pane_h >= HEX_ROW_MIN_PANE_H;
        let hex_reserve = if show_hex { HEX_ROW_RESERVE } else { 2.0 };
        let body_h = (ui.available_height() - hex_reserve).max(40.0);
        let row_w = ui.available_width().max(80.0);
        let left_w = (row_w - RECENT_STRIP_W - RECENT_STRIP_GAP).max(48.0);
        let (row_rect, _) = ui.allocate_exact_size(vec2(row_w, body_h), Sense::hover());

        let left_rect = Rect::from_min_size(row_rect.min, vec2(left_w, body_h));
        let strip_rect = Rect::from_min_size(pos2(left_rect.right() + RECENT_STRIP_GAP, row_rect.top()), vec2(RECENT_STRIP_W, body_h));

        ui.data_mut(|d| {
            d.insert_temp::<f32>(panels::color_field_fill_id(), body_h);
            d.insert_temp::<bool>(panels::color_field_suppress_readout_id(), is_cube);
        });
        {
            let mut left_ui = ui.new_child(UiBuilder::new().max_rect(left_rect).layout(Layout::top_down(Align::Center)));
            left_ui.set_clip_rect(left_ui.clip_rect().intersect(left_rect));
            if is_wheel {
                let wheel_side = left_w.min(body_h).max(28.0);
                let top_pad = ((body_h - wheel_side) * 0.5).max(0.0);
                if top_pad > 0.5 {
                    left_ui.add_space(top_pad);
                }
                panels::color_panel_ui::wheel_picker(app, &mut left_ui, left_w, wheel_side, false);
                crate::apply_color::track_focus(left_ui.ctx());
            } else {
                panels::color_panel_ui::panel(app, &mut left_ui);
            }
        }
        ui.data_mut(|d| d.remove_temp::<bool>(panels::color_field_suppress_readout_id()));
        {
            let mut strip_ui = ui.new_child(UiBuilder::new().max_rect(strip_rect).layout(Layout::top_down(Align::Center)));
            strip_ui.set_clip_rect(strip_ui.clip_rect().intersect(strip_rect));
            recent_handled = recent_colors_strip(app, &mut strip_ui, host, tokens);
        }

        if show_hex {
            studio_hex_rgb_readout(app, ui, tokens);
        }
    }

    let fg_changed = app.session.tools.foreground != fg_before;
    if host == DockHost::World && (fg_changed || app.session.tools.background != bg_before) {
        app.ui.world.message = None;
        app.ui.world.tools.color = app.session.tools.foreground;
    }
    if fg_changed && !recent_handled {
        app.ui.komaphone.dock.color_pick_dirty = true;
    }
    let ctx = ui.ctx().clone();
    flush_pending_recent_color(app, &ctx);
}

fn color_pane_header(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let swatches_tab = app.ui.komaphone.studio_swatches_tab;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let (outer, outer_resp) = ui.allocate_exact_size(vec2(132.0, PANE_HEADER_H), Sense::hover());
        let inner = outer.shrink(2.0);
        let mid_x = inner.center().x;
        let color_rect = Rect::from_min_max(inner.min, pos2(mid_x - 0.5, inner.max.y));
        let swatch_rect = Rect::from_min_max(pos2(mid_x + 0.5, inner.min.y), inner.max);
        let color_resp = ui.interact(color_rect, outer_resp.id.with("color-tab"), Sense::click());
        let swatch_resp = ui.interact(swatch_rect, outer_resp.id.with("swatches-tab"), Sense::click());
        if ui.is_rect_visible(outer) {
            ui.painter().rect(outer, CornerRadius::same(CONTROL_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
            paint_segment(ui, color_rect, &color_resp, "Color", ButtonState { selected: !swatches_tab, enabled: true }, tokens);
            paint_segment(ui, swatch_rect, &swatch_resp, "Swatches", ButtonState { selected: swatches_tab, enabled: true }, tokens);
        }
        color_resp.widget_info(|| WidgetInfo::selected(Role::Button, true, !swatches_tab, "Color tab"));
        swatch_resp.widget_info(|| WidgetInfo::selected(Role::Button, true, swatches_tab, "Swatches tab"));
        remember(ui, "studio.sidebar.color", &color_resp);
        remember(ui, "studio.sidebar.swatches", &swatch_resp);
        if color_resp.clicked() {
            app.ui.komaphone.studio_swatches_tab = false;
        } else if swatch_resp.clicked() {
            app.ui.komaphone.studio_swatches_tab = true;
        }

        if !swatches_tab {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let is_wheel = app.ui.color_panel.mode == ColorPanelMode::ColorWheel;
                let (icon_name, tip) = if is_wheel { ("grid-2x2", "Switch to Hue Cube") } else { ("circle-dot", "Switch to Color Wheel") };
                let mode_btn = crate::komaphone_studio::paint_icon_button(
                    ui,
                    vec2(PANE_HEADER_H, PANE_HEADER_H),
                    icon_name,
                    13.0,
                    ButtonState { selected: false, enabled: true },
                    tokens,
                );
                mode_btn.widget_info(|| WidgetInfo::labeled(Role::Button, true, tip));
                let mode_btn = attach_tooltip(mode_btn, tip, true);
                remember(ui, "studio.sidebar.colorMode", &mode_btn);
                if mode_btn.clicked() {
                    app.ui.color_panel.mode = if is_wheel { ColorPanelMode::HueCube } else { ColorPanelMode::ColorWheel };
                }
            });
        } else {
            forget_rect(ui.ctx(), "studio.sidebar.colorMode");
        }
    });
}

/// Renders the slim vertical recent-colors strip + top vector `⊘` clear button.
/// Returns `true` when the user clicked a swatch or the clear button this frame.
fn recent_colors_strip(app: &mut PhotocraftApp, ui: &mut Ui, host: DockHost, tokens: &Tokens) -> bool {
    ui.spacing_mut().item_spacing.y = 2.0;
    let has_recent = !app.ui.komaphone.quick_wheel.recent_colors.is_empty();
    let (clear_rect, clear_resp) = ui.allocate_exact_size(vec2(CLEAR_BTN_SIDE, CLEAR_BTN_SIDE), if has_recent { Sense::click() } else { Sense::hover() });
    if ui.is_rect_visible(clear_rect) {
        if has_recent && clear_resp.is_pointer_button_down_on() {
            ui.painter().rect_filled(clear_rect, CornerRadius::same(CHIP_RADIUS), tokens.pressed);
        } else if has_recent && clear_resp.hovered() {
            ui.painter().rect_filled(clear_rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let ink = if !has_recent {
            tokens.text_faint
        } else if clear_resp.hovered() {
            tokens.text
        } else {
            tokens.icon
        };
        paint_clear_icon(ui.painter(), clear_rect, ink);
    }
    clear_resp.widget_info(|| WidgetInfo::labeled(Role::Button, has_recent, "Clear recent colors"));
    let tip = if has_recent { "Clear recent colors" } else { "No recent colors" };
    let clear_resp = attach_tooltip(clear_resp, tip, has_recent);
    remember(ui, "dock.recent.clear", &clear_resp);

    let mut handled = false;
    if has_recent && clear_resp.clicked() {
        clear_recent_colors(&mut app.ui.komaphone.quick_wheel);
        app.ui.komaphone.dock.color_pick_dirty = false;
        handled = true;
    }

    let box_h = ui.available_height().max(16.0);
    let box_w = CLEAR_BTN_SIDE;
    let (box_rect, _) = ui.allocate_exact_size(vec2(box_w, box_h), Sense::hover());
    if ui.is_rect_visible(box_rect) {
        ui.painter().rect(box_rect, CornerRadius::same(2), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
    }

    let inner = box_rect.shrink(1.0);
    let count = app.ui.komaphone.quick_wheel.recent_colors.len().min(RECENT_COLOR_LIMIT);
    let swatch_h = (inner.height() / RECENT_COLOR_LIMIT as f32).clamp(RECENT_SWATCH_MIN_H, RECENT_SWATCH_MAX_H);
    let fg = app.session.tools.foreground;
    let current_fg = [fg[0].clamp(0.0, 1.0), fg[1].clamp(0.0, 1.0), fg[2].clamp(0.0, 1.0)];
    let mut picked: Option<[f32; 3]> = None;

    if inner.is_positive() {
        let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::top_down(Align::Min)));
        child.set_clip_rect(child.clip_rect().intersect(inner));
        child.spacing_mut().item_spacing = Vec2::ZERO;
        egui::ScrollArea::vertical()
            .id_salt(("komaphone-recent-colors", host as u8))
            .scroll_bar_visibility(ScrollBarVisibility::AlwaysHidden)
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let swatches: Vec<[f32; 3]> = app.ui.komaphone.quick_wheel.recent_colors.iter().copied().take(RECENT_COLOR_LIMIT).collect();
                for (i, rgb) in swatches.into_iter().enumerate() {
                    let (r, resp) = ui.allocate_exact_size(vec2(inner.width(), swatch_h), Sense::click());
                    let c = rgb32(rgb);
                    let [rb, gb, bb] = rgb_to_bytes(rgb);
                    let is_current = !app.ui.color_panel.background && colors_close(rgb, current_fg);
                    if ui.is_rect_visible(r) {
                        ui.painter().rect_filled(r, CornerRadius::ZERO, c);
                        if is_current || resp.hovered() {
                            let ring = if contrast_ratio(Color32::WHITE, c) >= contrast_ratio(Color32::BLACK, c) { Color32::WHITE } else { Color32::BLACK };
                            ui.painter().rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.5, ring), StrokeKind::Inside);
                        }
                    }
                    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Recent color {}", i + 1)));
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(format!("#{rb:02X}{gb:02X}{bb:02X}"));
                    remember(ui, &format!("dock.recent.{i}"), &resp);
                    if resp.clicked() {
                        picked = Some(rgb);
                    }
                }
            });
    }
    for i in count..RECENT_COLOR_LIMIT {
        forget_rect(ui.ctx(), &format!("dock.recent.{i}"));
    }

    if let Some(rgb) = picked {
        let ctx = ui.ctx().clone();
        app.ui.color_panel.background = false;
        apply_foreground_color(app, &ctx, host.target(), rgb);
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
        app.ui.komaphone.dock.color_pick_dirty = false;
        handled = true;
    }
    handled
}

// ------------------------------------------------------------------ 3. Brush Presets pane

enum PresetAction {
    Select(String),
    ToggleFavorite(String),
    ToggleTag { preset: String, tag: String },
    Reset(String),
    ResetAll,
}

fn presets_pane(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    ui.spacing_mut().item_spacing.y = 3.0;
    let hide_blenders = hides_blender_ui(app);
    let active_info = app
        .session
        .tools
        .current_preset
        .as_deref()
        .and_then(|name| app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name) && (!hide_blenders || !is_blender_preset(p))))
        .map(|p| (p.name.clone(), app.ui.komaphone.dock.active_override(p)));
    let active_preset = active_info.as_ref().map(|(name, _)| name.as_str());
    let active_override = active_info.as_ref().and_then(|(_, ov)| ov.as_ref());

    let matched = app.ui.komaphone.dock.filtered_indices(&app.session.tools.presets, hide_blenders);
    let modified_count = app.ui.komaphone.dock.modified_count(&app.session.tools.presets, hide_blenders);
    let is_filtered = app.ui.komaphone.dock.filter != PresetFilter::All || !app.ui.komaphone.dock.search.trim().is_empty();

    let mut actions: Vec<PresetAction> = Vec::new();
    presets_header(app, ui, active_preset, active_override, modified_count, is_filtered.then_some(matched.len()), tokens, &mut actions);
    presets_top_controls(app, ui, hide_blenders, tokens);
    widgets::hairline(ui);

    let grid_h = ui.available_height().max(24.0);
    let grid_w = ui.available_width().max(80.0);
    let (grid_rect, _) = ui.allocate_exact_size(vec2(grid_w, grid_h), Sense::hover());
    {
        let mut grid_ui = ui.new_child(UiBuilder::new().max_rect(grid_rect).layout(Layout::top_down(Align::Min)));
        grid_ui.set_clip_rect(grid_ui.clip_rect().intersect(grid_rect));
        presets_grid(app, &mut grid_ui, &matched, active_preset, modified_count, tokens, &mut actions);
    }

    // Forget rects for presets hidden by the current filter/search.
    let ctx = ui.ctx().clone();
    let mut visible_mask = vec![false; app.session.tools.presets.len()];
    for &idx in &matched {
        if let Some(slot) = visible_mask.get_mut(idx) {
            *slot = true;
        }
    }
    for (idx, preset) in app.session.tools.presets.iter().enumerate() {
        if !visible_mask.get(idx).copied().unwrap_or(false) {
            forget_rect(&ctx, &format!("dock.preset.{}", preset.name));
        }
    }

    for action in actions {
        match action {
            PresetAction::Select(name) => {
                select_preset(app, &name, true);
            }
            PresetAction::ToggleFavorite(name) => {
                app.ui.komaphone.dock.toggle_favorite(&name);
            }
            PresetAction::ToggleTag { preset, tag } => {
                app.ui.komaphone.dock.toggle_tag(&preset, &tag);
            }
            PresetAction::Reset(name) => {
                reset_preset(app, &name);
            }
            PresetAction::ResetAll => {
                reset_all_overrides(app);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn presets_header(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    active_preset: Option<&str>,
    active_override: Option<&PresetOverride>,
    modified_count: usize,
    filtered_count: Option<usize>,
    tokens: &Tokens,
    actions: &mut Vec<PresetAction>,
) {
    let has_active = active_preset.is_some();
    let is_fav = active_preset.is_some_and(|n| app.ui.komaphone.dock.is_favorite(n));
    let has_override = active_override.is_some();

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        let title = match filtered_count {
            Some(n) => format!("Brush Presets ({n})"),
            None => "Brush Presets".to_owned(),
        };
        ui.add(egui::Label::new(RichText::new(title).font(theme::semibold(11.5)).color(tokens.text)).selectable(false).truncate());

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;

            // Reset preset button: prominent labeled `Reset` pill when active preset is modified,
            // compact disabled icon when stock so chrome stays quiet and control ID stays stable.
            let reset_enabled = has_override;
            let reset_resp = if reset_enabled {
                paint_reset_pill(ui, HEADER_ICON_SIDE, tokens.chrome, tokens)
            } else {
                let (reset_rect, resp) = ui.allocate_exact_size(vec2(HEADER_ICON_SIDE, HEADER_ICON_SIDE), Sense::hover());
                paint_header_icon_chrome(ui, reset_rect, &resp, false, false, tokens);
                paint_reset_icon(ui.painter(), reset_rect, tokens.text_faint);
                resp
            };
            reset_resp.widget_info(|| WidgetInfo::labeled(Role::Button, reset_enabled, "Reset active brush preset"));
            let reset_tip = match (active_preset, active_override) {
                (Some(name), Some(ov)) => {
                    let summary = ov.summary();
                    if summary.is_empty() {
                        format!("Reset {name} to default settings")
                    } else {
                        format!("Reset {name} to default settings\nModified: {summary}")
                    }
                }
                (Some(_), None) => "Preset uses default settings".to_owned(),
                _ => "Select a preset to reset".to_owned(),
            };
            let reset_resp = attach_tooltip(reset_resp, &reset_tip, reset_enabled);
            remember(ui, "dock.presets.reset", &reset_resp);
            if reset_enabled
                && reset_resp.clicked()
                && let Some(name) = active_preset
            {
                actions.push(PresetAction::Reset(name.to_owned()));
            }

            // Tags popover button
            let popup_id = Id::unique("komaphone-dock-preset-tags-popup");
            let popup_open = Popup::is_id_open(ui.ctx(), popup_id);
            let (tag_rect, tag_resp) = ui.allocate_exact_size(vec2(HEADER_ICON_SIDE, HEADER_ICON_SIDE), Sense::click());
            paint_header_icon_chrome(ui, tag_rect, &tag_resp, popup_open, true, tokens);
            let tag_ink = if popup_open {
                tokens.primary_text
            } else if tag_resp.hovered() {
                tokens.text
            } else {
                tokens.icon
            };
            paint_tag_icon(ui.painter(), tag_rect, tag_ink);
            tag_resp.widget_info(|| WidgetInfo::selected(Role::Button, true, popup_open, "Manage brush preset tags"));
            let tag_resp = attach_tooltip(tag_resp, "Tags, favorite & reset options", true);
            remember(ui, "dock.presets.tagMenu", &tag_resp);

            let mut popover_drawn = false;
            Popup::from_toggle_button_response(&tag_resp)
                .id(popup_id)
                .align(RectAlign::TOP_END)
                .align_alternatives(&[RectAlign::BOTTOM_END, RectAlign::LEFT_START])
                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                .frame(
                    egui::Frame::NONE
                        .fill(tokens.card)
                        .stroke(Stroke::new(1.0, tokens.card_border))
                        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
                        .inner_margin(Margin::same(8)),
                )
                .show(|ui| {
                    popover_drawn = true;
                    ui.set_width(204.0);
                    tags_popover_body(app, ui, active_preset, has_override, modified_count, tokens, actions);
                });
            if !popover_drawn {
                forget_rect(ui.ctx(), "dock.presets.resetAll");
            }

            // Favorite star button
            let (fav_rect, fav_resp) =
                ui.allocate_exact_size(vec2(HEADER_ICON_SIDE, HEADER_ICON_SIDE), if has_active { Sense::click() } else { Sense::hover() });
            paint_header_icon_chrome(ui, fav_rect, &fav_resp, false, has_active, tokens);
            let fav_ink = if !has_active {
                tokens.text_faint
            } else if is_fav {
                star_color_on(tokens, if fav_resp.hovered() { tokens.hover } else { tokens.chrome })
            } else if fav_resp.hovered() {
                tokens.text
            } else {
                tokens.icon
            };
            paint_star_icon(ui.painter(), fav_rect.center(), 6.0, is_fav, fav_ink);
            fav_resp.widget_info(|| WidgetInfo::selected(Role::Button, has_active, is_fav, "Toggle favorite brush preset"));
            let fav_tip = match active_preset {
                Some(name) if is_fav => format!("Remove {name} from Favorites"),
                Some(name) => format!("Add {name} to Favorites"),
                None => "Select a preset to favorite".to_owned(),
            };
            let fav_resp = attach_tooltip(fav_resp, &fav_tip, has_active);
            remember(ui, "dock.presets.favorite", &fav_resp);
            if has_active
                && fav_resp.clicked()
                && let Some(name) = active_preset
            {
                actions.push(PresetAction::ToggleFavorite(name.to_owned()));
            }
        });
    });
}

fn tags_popover_body(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    active_preset: Option<&str>,
    active_modified: bool,
    modified_count: usize,
    tokens: &Tokens,
    actions: &mut Vec<PresetAction>,
) {
    ui.spacing_mut().item_spacing.y = 4.0;
    let heading = active_preset.unwrap_or("No preset selected");
    ui.add(egui::Label::new(RichText::new(heading).font(theme::semibold(11.5)).color(tokens.text)).selectable(false).truncate());
    if let Some(name) = active_preset {
        let mut fav = app.ui.komaphone.dock.is_favorite(name);
        if ui.checkbox(&mut fav, "Favorite").changed() {
            actions.push(PresetAction::ToggleFavorite(name.to_owned()));
        }
        widgets::hairline(ui);
    }

    let tags = app.ui.komaphone.dock.sorted_tags();
    if tags.is_empty() {
        ui.add(egui::Label::new(RichText::new("No custom tags yet.").size(11.0).color(tokens.accessible_meta_on(tokens.card))).selectable(false));
    } else {
        let mut delete_tag: Option<String> = None;
        for tag in &tags {
            ui.horizontal(|ui| {
                if let Some(name) = active_preset {
                    let mut checked = app.ui.komaphone.dock.has_tag(name, tag);
                    if ui.checkbox(&mut checked, tag.as_str()).changed() {
                        actions.push(PresetAction::ToggleTag { preset: name.to_owned(), tag: tag.clone() });
                    }
                } else {
                    ui.label(RichText::new(format!("#{tag}")).size(11.5).color(tokens.text));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (r, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::click());
                    if ui.is_rect_visible(r) {
                        if resp.hovered() {
                            ui.painter().rect_filled(r, CornerRadius::same(2), tokens.hover);
                        }
                        paint_close_x_icon(ui.painter(), r, if resp.hovered() { tokens.text } else { tokens.text_dim });
                    }
                    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Delete tag {tag}")));
                    if resp.on_hover_text(format!("Delete tag \"{tag}\"")).clicked() {
                        delete_tag = Some(tag.clone());
                    }
                });
            });
        }
        if let Some(tag) = delete_tag {
            app.ui.komaphone.dock.delete_custom_tag(&tag);
        }
    }

    widgets::hairline(ui);
    let mut submit = false;
    ui.horizontal(|ui| {
        let input_w = (ui.available_width() - 42.0).max(80.0);
        let edit = ui
            .add(egui::TextEdit::singleline(&mut app.ui.komaphone.dock.new_tag_input).char_limit(MAX_TAG_CHARS).desired_width(input_w).hint_text("New tag…"))
            .accessible_name("New brush tag name");
        if edit.changed() {
            app.ui.komaphone.dock.new_tag_error = None;
        }
        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            submit = true;
        }
        if ui.button("Add").clicked() {
            submit = true;
        }
    });
    if submit {
        let raw = app.ui.komaphone.dock.new_tag_input.clone();
        match app.ui.komaphone.dock.add_custom_tag(&raw) {
            Ok(tag) => {
                app.ui.komaphone.dock.new_tag_input.clear();
                app.ui.komaphone.dock.new_tag_error = None;
                if let Some(name) = active_preset {
                    actions.push(PresetAction::ToggleTag { preset: name.to_owned(), tag });
                }
            }
            Err(err) => {
                app.ui.komaphone.dock.new_tag_error = Some(err.to_owned());
            }
        }
    }
    if let Some(err) = app.ui.komaphone.dock.new_tag_error.as_deref() {
        let color = if contrast_ratio(tokens.danger, tokens.card) >= 4.5 { tokens.danger } else { tokens.text };
        ui.add(egui::Label::new(RichText::new(err).size(10.5).color(color)).wrap().selectable(false));
    }

    if active_preset.is_some() || modified_count > 0 {
        widgets::hairline(ui);
    }
    if let Some(name) = active_preset {
        let btn = ui.add_enabled(active_modified, egui::Button::new("Reset preset"));
        if btn.clicked() {
            actions.push(PresetAction::Reset(name.to_owned()));
            ui.close();
        }
    }
    if modified_count > 0 {
        let label = format!("Reset all modified ({modified_count})");
        let btn = ui.button(&label).on_hover_text("Restore every modified brush preset to its default settings");
        remember(ui, "dock.presets.resetAll", &btn);
        if btn.clicked() {
            actions.push(PresetAction::ResetAll);
            ui.close();
        }
    } else {
        forget_rect(ui.ctx(), "dock.presets.resetAll");
    }
}

/// Pinned top Search + category/tag Filter controls above the Brush Presets scroll grid (`UDB-11`).
/// Places Search (left) and Filter (right) on one compact row at normal dock widths so the scroll
/// area keeps room for two full 3-column rows at 720p, and stacks cleanly if narrowed below 210 pt.
fn presets_top_controls(app: &mut PhotocraftApp, ui: &mut Ui, hide_blenders: bool, tokens: &Tokens) {
    let avail_w = ui.available_width().max(80.0);
    if avail_w >= 210.0 {
        let gap = 4.0;
        let filter_w = (avail_w * 0.42).clamp(96.0, 114.0);
        let search_w = (avail_w - filter_w - gap).max(96.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            presets_search_box(app, ui, search_w, tokens);
            presets_filter_dropdown(app, ui, hide_blenders, filter_w);
        });
    } else {
        presets_search_box(app, ui, avail_w, tokens);
        presets_filter_dropdown(app, ui, hide_blenders, avail_w);
    }
}

fn presets_filter_dropdown(app: &mut PhotocraftApp, ui: &mut Ui, hide_blenders: bool, width: f32) {
    let options = filter_options(&app.session.tools.presets, &app.ui.komaphone.dock, hide_blenders);
    let refs: Vec<(PresetFilter, &str)> = options.iter().map(|(f, s)| (f.clone(), s.as_str())).collect();
    let w = width.max(80.0);
    let resp = ui
        .allocate_ui_with_layout(vec2(w, FILTER_ROW_H), Layout::left_to_right(Align::Center), |ui| {
            widgets::dropdown_literal(ui, "komaphone-dock-preset-filter", "Brush preset category filter", &mut app.ui.komaphone.dock.filter, &refs, w);
        })
        .response;
    remember(ui, "dock.presets.filter", &resp);
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PresetGridLayout {
    cols: usize,
    cell_w: f32,
    left_pad: f32,
}

/// Computes the Brush Presets grid column count (capped at [`PRESET_GRID_COLS`]), tile width,
/// and centering left padding for `avail_w` without exceeding `avail_w` (reserving room for the
/// vertical scrollbar gutter whenever the dock is wide enough).
fn preset_grid_layout(avail_w: f32) -> PresetGridLayout {
    let safe_w = if avail_w.is_finite() { avail_w.max(0.0) } else { DEFAULT_DOCK_WIDTH - 16.0 };
    let gutter = if safe_w >= PRESET_MIN_CELL_W + PRESET_SCROLL_GUTTER { PRESET_SCROLL_GUTTER } else { 0.0 };
    let inner_w = (safe_w - gutter).max(1.0);
    let max_fit = (((inner_w + PRESET_GRID_GAP) / (PRESET_MIN_CELL_W + PRESET_GRID_GAP)).floor() as usize).max(1);
    let cols = max_fit.min(PRESET_GRID_COLS);
    let gaps = PRESET_GRID_GAP * (cols.saturating_sub(1) as f32);
    let cell_w = ((inner_w - gaps) / cols as f32).floor().max(1.0);
    let used_w = cols as f32 * cell_w + gaps;
    let left_pad = ((inner_w - used_w) * 0.5).max(0.0).floor();
    PresetGridLayout { cols, cell_w, left_pad }
}

/// Computes a row-aligned vertical scroll offset so auto-scrolling to `target_row` never lands
/// mid-row and leaves a half-clipped row caption dangling at the top of the scroll viewport.
fn row_aligned_scroll_y(target_row: usize, row_count: usize, row_stride: f32, row_gap: f32, viewport_h: f32) -> f32 {
    if row_count == 0 || !row_stride.is_finite() || row_stride <= 0.0 || !viewport_h.is_finite() || viewport_h <= 0.0 {
        return 0.0;
    }
    let content_h = (row_count as f32 * row_stride - row_gap).max(0.0);
    let max_scroll = (content_h - viewport_h).max(0.0);
    if max_scroll <= 0.0 {
        return 0.0;
    }
    let visible_rows = ((viewport_h + row_gap) / row_stride).floor().max(1.0) as usize;
    let max_top_row = row_count.saturating_sub(visible_rows);
    let top_row = target_row.saturating_sub(visible_rows / 2).min(max_top_row);
    let mut y = (top_row as f32 * row_stride).clamp(0.0, max_scroll);
    let row_top = target_row as f32 * row_stride;
    let row_bottom = row_top + (row_stride - row_gap);
    if row_top < y || row_bottom > y + viewport_h {
        y = row_top.clamp(0.0, max_scroll);
    }
    y
}

#[allow(clippy::too_many_arguments)]
fn presets_grid(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    matched: &[usize],
    active_preset: Option<&str>,
    modified_count: usize,
    tokens: &Tokens,
    actions: &mut Vec<PresetAction>,
) {
    if matched.is_empty() {
        let msg = if app.ui.komaphone.dock.filter == PresetFilter::Favorites && app.ui.komaphone.dock.search.trim().is_empty() {
            "No favorite brushes yet."
        } else {
            "No matching brushes."
        };
        ui.centered_and_justified(|ui| {
            ui.add(egui::Label::new(RichText::new(msg).size(11.0).color(tokens.accessible_meta_on(tokens.chrome))).selectable(false));
        });
        return;
    }

    let grid_layout = preset_grid_layout(ui.available_width());
    let (left_pad, cols, cell_w) = (grid_layout.left_pad, grid_layout.cols, grid_layout.cell_w);
    let row_count = matched.len().div_ceil(cols);
    let row_stride = PRESET_CELL_H + PRESET_GRID_GAP;
    let all_tags = app.ui.komaphone.dock.sorted_tags();

    // Reset scroll cleanly to the top whenever the search text or category/tag filter changes.
    let query_track_id = egui::Id::unique("komaphone-dock-presets-last-query");
    let cur_query = (app.ui.komaphone.dock.filter.clone(), app.ui.komaphone.dock.search.clone());
    let prev_query = ui.data(|d| d.get_temp::<(PresetFilter, String)>(query_track_id));
    let query_changed = prev_query.as_ref().is_some_and(|p| p != &cur_query);
    ui.data_mut(|d| d.insert_temp(query_track_id, cur_query));

    // TBF-03-EW + UDB-11: auto-scroll the presets grid to a clean whole-row boundary whenever
    // `active_preset` changes so the selected brush tile stays in view with no dangling top captions.
    let scroll_track_id = egui::Id::unique("komaphone-dock-presets-last-active");
    let prev_active = ui.data(|d| d.get_temp::<Option<String>>(scroll_track_id)).flatten();
    let active_changed = match (prev_active.as_deref(), active_preset) {
        (Some(prev), Some(cur)) => !prev.eq_ignore_ascii_case(cur),
        (None, Some(_)) => true,
        _ => false,
    };
    ui.data_mut(|d| d.insert_temp::<Option<String>>(scroll_track_id, active_preset.map(str::to_owned)));
    let target_scroll_y = if query_changed {
        Some(0.0)
    } else if active_changed
        && let Some(cur) = active_preset
        && let Some(pos) = matched.iter().position(|&idx| app.session.tools.presets.get(idx).is_some_and(|p| p.name.eq_ignore_ascii_case(cur)))
    {
        let viewport_h = ui.available_height().max(row_stride);
        Some(row_aligned_scroll_y(pos / cols, row_count, row_stride, PRESET_GRID_GAP, viewport_h))
    } else {
        None
    };

    // Match `ui.spacing().item_spacing.y` to `PRESET_GRID_GAP` so `ScrollArea::show_rows`'s
    // virtualization math (`PRESET_CELL_H + PRESET_GRID_GAP`) matches rendered row heights exactly.
    ui.spacing_mut().item_spacing.y = PRESET_GRID_GAP;
    let mut scroll = egui::ScrollArea::vertical().id_salt("komaphone-dock-presets-grid").auto_shrink([false, false]);
    if let Some(y) = target_scroll_y {
        scroll = scroll.vertical_scroll_offset(y);
    }
    scroll.show_rows(ui, PRESET_CELL_H, row_count, |ui, row_range| {
        ui.spacing_mut().item_spacing = vec2(0.0, PRESET_GRID_GAP);
        for row in row_range {
            let start = row * cols;
            let end = (start + cols).min(matched.len());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                if left_pad > 0.0 {
                    ui.add_space(left_pad);
                }
                for (col, &preset_idx) in matched.get(start..end).into_iter().flatten().enumerate() {
                    if col > 0 {
                        ui.add_space(PRESET_GRID_GAP);
                    }
                    let Some(preset) = app.session.tools.presets.get(preset_idx) else { continue };
                    let is_active = active_preset.is_some_and(|a| a.eq_ignore_ascii_case(&preset.name));
                    let is_fav = app.ui.komaphone.dock.is_favorite(&preset.name);
                    let active_ov = app.ui.komaphone.dock.active_override(preset);
                    let ov_summary = active_ov.as_ref().map(PresetOverride::summary);
                    let has_ov = active_ov.is_some();
                    let eff_size = app.ui.komaphone.dock.effective_size(preset);
                    let assigned = app.ui.komaphone.dock.tags_for(&preset.name);
                    preset_tile(
                        ui,
                        preset,
                        TileFlags { cell_w, active: is_active, favorite: is_fav, modified: has_ov, effective_size: eff_size, modified_count },
                        ov_summary.as_deref(),
                        assigned,
                        &all_tags,
                        tokens,
                        actions,
                    );
                }
            });
        }
    });
}

#[derive(Clone, Copy)]
struct TileFlags {
    cell_w: f32,
    active: bool,
    favorite: bool,
    modified: bool,
    effective_size: f32,
    modified_count: usize,
}

#[allow(clippy::too_many_arguments)]
fn preset_tile(
    ui: &mut Ui,
    preset: &BrushPreset,
    flags: TileFlags,
    override_summary: Option<&str>,
    assigned_tags: &[String],
    all_tags: &[String],
    tokens: &Tokens,
    actions: &mut Vec<PresetAction>,
) {
    // UDB-11: suppress orphan bottom slivers of scrolled-off tiles so disembodied captions never
    // dangle at the top edge of the scroll viewport and the blank strip never intercepts pointer
    // hover, tooltip, click, or context-menu events.
    let clip = ui.clip_rect();
    let expected_top = ui.cursor().min.y;
    let expected_dangling_top_sliver = expected_top < clip.top() && (expected_top + PRESET_CELL_H) - clip.top() < 16.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(flags.cell_w, PRESET_CELL_H), if expected_dangling_top_sliver { Sense::hover() } else { Sense::click() });
    let visible_below_top = rect.bottom() - clip.top();
    let dangling_top_sliver = rect.top() < clip.top() && visible_below_top < 16.0;
    if dangling_top_sliver {
        forget_rect(ui.ctx(), &format!("dock.preset.{}", preset.name));
        return;
    }
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, flags.active, &preset.name));
    remember_rect(ui.ctx(), clip, &format!("dock.preset.{}", preset.name), rect);

    if ui.is_rect_visible(rect) {
        let (fill, border, border_w, fg_ink, meta_ink, base_bg) = if flags.active {
            let (fg, meta) = tokens.accent_soft_text_pair(tokens.chrome);
            (tokens.accent_soft, tokens.accent, 1.5, fg, meta, composite_over(tokens.accent_soft, tokens.chrome))
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, 1.0, tokens.text, tokens.accessible_meta_on(tokens.hover), tokens.hover)
        } else {
            (tokens.field, tokens.card_border, 1.0, tokens.text, tokens.accessible_meta_on(tokens.field), tokens.field)
        };
        let p = ui.painter();
        p.rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(border_w, border), StrokeKind::Inside);

        let top_band_unclipped = rect.top() >= clip.top() - 1.0 && rect.top() + 12.5 <= clip.bottom() + 0.5;
        if top_band_unclipped {
            let size_str = format!("{}", flags.effective_size.round().clamp(1.0, 5000.0) as i32);
            let size_galley = p.layout_no_wrap(size_str, theme::mono(8.5), meta_ink);
            let size_w = size_galley.size().x;
            p.galley(pos2(rect.left() + 3.0, rect.top() + 2.0), size_galley, meta_ink);
            if flags.favorite {
                let star_ink = star_color_on(tokens, base_bg);
                paint_star_icon(p, pos2(rect.right() - 7.0, rect.top() + 7.0), 4.0, true, star_ink);
            }
            if flags.modified {
                let (badge_fill, badge_border, badge_fg) = modified_badge_colors(tokens, base_bg);
                let badge_right = if flags.favorite { rect.right() - 13.0 } else { rect.right() - 2.5 };
                let avail_w = badge_right - (rect.left() + 3.0 + size_w + 1.5);
                let (label, bw) = if avail_w >= 21.0 { ("Mod", 21.0) } else { ("M", 11.5) };
                let badge_rect = Rect::from_min_size(pos2((badge_right - bw).max(rect.left() + 2.0), rect.top() + 1.5), vec2(bw, 10.5));
                paint_modified_badge(p, badge_rect, label, badge_fill, badge_border, badge_fg);
            }
        }

        let stroke_tex = brush_preview::stroke_texture(ui.ctx(), &format!("koma-dock-stroke:{}", preset.name), &preset.brush, 112, 40, fg_ink);
        let stroke_rect = Rect::from_min_max(pos2(rect.left() + 3.0, rect.top() + 13.5), pos2(rect.right() - 3.0, rect.bottom() - 14.5));
        if stroke_rect.is_positive() {
            p.image(stroke_tex.id(), stroke_rect, full_uv(), Color32::WHITE);
        }

        let name_color = if flags.active { fg_ink } else { meta_ink };
        let galley = crate::tab_strip::elided(ui, &preset.name, FontId::proportional(9.0), name_color, (flags.cell_w - 6.0).max(1.0));
        let tx = (rect.center().x - galley.size().x * 0.5).max(rect.left() + 3.0);
        let ty = rect.bottom() - galley.size().y - 2.0;
        let caption_unclipped = ty >= clip.top() + 0.5 && rect.bottom() - 1.5 <= clip.bottom() + 0.5 && clip.top() <= stroke_rect.center().y;
        if caption_unclipped {
            p.galley(pos2(tx, ty), galley, name_color);
        }
    }

    let mut tip = format!("{}\n{} · {:.0} px", preset.name, if preset.group.is_empty() { "General" } else { &preset.group }, flags.effective_size);
    if flags.modified {
        if let Some(summary) = override_summary.filter(|s| !s.is_empty()) {
            tip.push_str("\nModified: ");
            tip.push_str(summary);
        } else {
            tip.push_str("\nModified from default");
        }
        tip.push_str("\nRight-click or click Reset to restore defaults");
    }
    if !assigned_tags.is_empty() {
        tip.push_str("\nTags: ");
        tip.push_str(&assigned_tags.join(", "));
    }
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip);
    if resp.clicked() {
        actions.push(PresetAction::Select(preset.name.clone()));
    }
    let preset_name = preset.name.clone();
    resp.context_menu(|ui| {
        let fav_label = if flags.favorite { "Remove from Favorites" } else { "Add to Favorites" };
        if ui.button(fav_label).clicked() {
            actions.push(PresetAction::ToggleFavorite(preset_name.clone()));
            ui.close();
        }
        if !all_tags.is_empty() {
            ui.separator();
            ui.label(RichText::new("Tags").size(10.5).color(tokens.text_dim));
            for tag in all_tags {
                let mut has = assigned_tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
                if ui.checkbox(&mut has, tag.as_str()).changed() {
                    actions.push(PresetAction::ToggleTag { preset: preset_name.clone(), tag: tag.clone() });
                }
            }
        }
        ui.separator();
        if ui.add_enabled(flags.modified, egui::Button::new("Reset preset")).clicked() {
            actions.push(PresetAction::Reset(preset_name.clone()));
            ui.close();
        }
        if flags.modified_count > 1 || (flags.modified_count > 0 && !flags.modified) {
            let label = format!("Reset all modified ({})", flags.modified_count);
            if ui.button(label).clicked() {
                actions.push(PresetAction::ResetAll);
                ui.close();
            }
        }
    });
}

fn presets_search_box(app: &mut PhotocraftApp, ui: &mut Ui, width: f32, tokens: &Tokens) {
    let w = width.max(80.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, SEARCH_ROW_H), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
    }
    let has_text = !app.ui.komaphone.dock.search.is_empty();
    let clear_w = if has_text { 18.0 } else { 0.0 };
    let icon_rect = Rect::from_min_size(pos2(rect.left() + 4.0, rect.top()), vec2(14.0, rect.height()));
    if ui.is_rect_visible(icon_rect) {
        icons::paint(ui, icon_rect, "search", 11.0, tokens.text_dim);
    }
    let input_rect = Rect::from_min_max(
        pos2(icon_rect.right() + 2.0, rect.top() + 2.0),
        pos2((rect.right() - clear_w - 4.0).max(icon_rect.right() + 12.0), rect.bottom() - 2.0),
    );
    let mut child = ui.new_child(UiBuilder::new().max_rect(input_rect).layout(Layout::left_to_right(Align::Center)));
    let edit = child
        .add(
            egui::TextEdit::singleline(&mut app.ui.komaphone.dock.search)
                .id(Id::unique("komaphone-dock-preset-search"))
                .hint_text("Search brushes…")
                .desired_width(input_rect.width())
                .frame(egui::Frame::NONE)
                .font(FontId::proportional(11.0)),
        )
        .accessible_name("Search brush presets");
    remember(ui, "dock.presets.search", &edit);

    if has_text {
        let clear_rect = Rect::from_min_size(pos2(rect.right() - 19.0, rect.top() + 3.0), vec2(16.0, 16.0));
        let clear_resp = ui.interact(clear_rect, Id::unique("komaphone-dock-preset-search-clear"), Sense::click());
        if ui.is_rect_visible(clear_rect) {
            if clear_resp.hovered() {
                ui.painter().rect_filled(clear_rect, CornerRadius::same(2), tokens.hover);
            }
            paint_close_x_icon(ui.painter(), clear_rect, if clear_resp.hovered() { tokens.text } else { tokens.icon });
        }
        clear_resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Clear brush search"));
        let clear_resp = clear_resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Clear search");
        remember(ui, "dock.presets.search.clear", &clear_resp);
        if clear_resp.clicked() {
            app.ui.komaphone.dock.search.clear();
        }
    } else {
        forget_rect(ui.ctx(), "dock.presets.search.clear");
    }
}

/// High-contrast theme-Token `(fill, border, text)` colors for the on-tile Modified badge and
/// visible Reset pill, achieving >= 3.0:1 graphical contrast on `surface_bg` and >= 4.5:1 WCAG AA
/// text contrast on `fill` across all 14 dark and light themes.
pub(crate) fn modified_badge_colors(tokens: &Tokens, surface_bg: Color32) -> (Color32, Color32, Color32) {
    let best_fg = |fill: Color32| -> Color32 {
        [tokens.primary_text, tokens.text, tokens.canvas, tokens.chrome, tokens.dock, tokens.card]
            .into_iter()
            .max_by(|&a, &b| contrast_ratio(a, fill).total_cmp(&contrast_ratio(b, fill)))
            .unwrap_or(tokens.text)
    };
    let candidates = [
        tokens.warning,
        mix_color(tokens.warning, tokens.text, 0.25),
        mix_color(tokens.warning, tokens.text, 0.45),
        tokens.primary_bg,
        tokens.accent,
        tokens.text,
    ];
    for fill in candidates {
        let fg = best_fg(fill);
        if contrast_ratio(fill, surface_bg) >= 3.0 && contrast_ratio(fg, fill) >= 4.5 {
            let border = mix_color(fill, fg, 0.24);
            return (fill, border, fg);
        }
    }
    let fill = tokens.primary_bg;
    let fg = best_fg(fill);
    (fill, tokens.accent_border, fg)
}

/// Paints a compact theme-Token rounded pill badge (e.g. `"Mod"` or `"M"`) inside `rect`.
pub(crate) fn paint_modified_badge(painter: &egui::Painter, rect: Rect, label: &str, fill: Color32, border: Color32, fg: Color32) {
    painter.rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
    let galley = painter.layout_no_wrap(label.to_owned(), theme::semibold(8.0), fg);
    let pos = pos2(rect.center().x - galley.size().x * 0.5, rect.center().y - galley.size().y * 0.5);
    painter.galley(pos, galley, fg);
}

/// Paints a visible theme-Token `↺ Reset` pill button suitable for panel headers and pickers.
pub(crate) fn paint_reset_pill(ui: &mut Ui, height: f32, surface_bg: Color32, tokens: &Tokens) -> Response {
    let (base_fill, base_border, base_fg) = modified_badge_colors(tokens, surface_bg);
    let label_galley = ui.painter().layout_no_wrap("Reset".to_owned(), theme::semibold(10.5), base_fg);
    let pill_w = (16.0 + label_galley.size().x + 9.0).clamp(50.0, 68.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(pill_w, height), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if resp.is_pointer_button_down_on() {
            mix_color(base_fill, base_fg, 0.16)
        } else if resp.hovered() {
            mix_color(base_fill, base_fg, 0.08)
        } else {
            base_fill
        };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, base_border), StrokeKind::Inside);
        let icon_rect = Rect::from_min_size(pos2(rect.left() + 3.0, rect.center().y - 7.0), vec2(14.0, 14.0));
        paint_reset_icon(ui.painter(), icon_rect, base_fg);
        let text_pos = pos2(icon_rect.right() + 1.5, rect.center().y - label_galley.size().y * 0.5);
        ui.painter().galley(text_pos, label_galley, base_fg);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

// ------------------------------------------------------------------ Vector icons (zero tofu)

fn paint_header_icon_chrome(ui: &Ui, rect: Rect, resp: &Response, selected: bool, enabled: bool, tokens: &Tokens) {
    if !ui.is_rect_visible(rect) || !enabled {
        return;
    }
    let (fill, border) = if selected {
        (tokens.primary_bg, Stroke::new(1.0, tokens.accent_border))
    } else if resp.is_pointer_button_down_on() {
        (tokens.pressed, Stroke::new(1.0, tokens.field_border))
    } else if resp.hovered() {
        (tokens.hover, Stroke::new(1.0, tokens.field_border))
    } else {
        (Color32::TRANSPARENT, Stroke::NONE)
    };
    if fill != Color32::TRANSPARENT || border != Stroke::NONE {
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, border, StrokeKind::Inside);
    }
}

fn star_color_on(tokens: &Tokens, bg: Color32) -> Color32 {
    if contrast_ratio(tokens.warning, bg) >= 3.0 {
        tokens.warning
    } else if contrast_ratio(tokens.accent, bg) >= 3.0 {
        tokens.accent
    } else {
        tokens.text
    }
}

/// Crisp vector `⊘` (circle with diagonal slash) for clearing recent colors.
pub(crate) fn paint_clear_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = (rect.width().min(rect.height()) * 0.34).clamp(3.0, 8.0);
    let stroke = Stroke::new(1.35, color);
    painter.circle_stroke(c, r, stroke);
    let d = r * std::f32::consts::FRAC_1_SQRT_2 * 0.92;
    painter.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], stroke);
}

/// Crisp vector `×` close/clear icon.
pub(crate) fn paint_close_x_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let d = (rect.width().min(rect.height()) * 0.25).clamp(2.5, 6.0);
    let stroke = Stroke::new(1.35, color);
    painter.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], stroke);
    painter.line_segment([pos2(c.x + d, c.y - d), pos2(c.x - d, c.y + d)], stroke);
}

/// Crisp 5-point vector star (filled when `filled`, outlined otherwise).
pub(crate) fn paint_star_icon(painter: &egui::Painter, center: Pos2, outer_r: f32, filled: bool, color: Color32) {
    let inner_r = outer_r * 0.44;
    let mut pts = Vec::with_capacity(10);
    for i in 0..10 {
        let angle = -FRAC_PI_2 + (i as f32) * (TAU / 10.0);
        let r = if i % 2 == 0 { outer_r } else { inner_r };
        pts.push(center + vec2(angle.cos(), angle.sin()) * r);
    }
    if filled {
        // Fan triangles from center avoid concave-polygon artifacts.
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(center, color);
        for &pt in &pts {
            mesh.colored_vertex(pt, color);
        }
        for i in 0..10u32 {
            mesh.add_triangle(0, 1 + i, 1 + ((i + 1) % 10));
        }
        painter.add(mesh);
    } else {
        painter.add(Shape::closed_line(pts, Stroke::new(1.2, color)));
    }
}

/// Crisp vector label tag outline + pinhole.
fn paint_tag_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let pts = vec![pos2(c.x - 4.5, c.y - 4.5), pos2(c.x - 0.2, c.y - 4.5), pos2(c.x + 5.0, c.y + 0.7), pos2(c.x + 0.7, c.y + 5.0), pos2(c.x - 4.5, c.y - 0.2)];
    painter.add(Shape::closed_line(pts, Stroke::new(1.2, color)));
    painter.circle_filled(pos2(c.x - 2.3, c.y - 2.0), 1.0, color);
}

/// Crisp vector counter-clockwise reset arrow.
fn paint_reset_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let r = 4.6;
    let stroke = Stroke::new(1.25, color);
    let steps = 14usize;
    let start = -2.15_f32;
    let end = 2.65_f32;
    let pts: Vec<Pos2> = (0..=steps)
        .map(|i| {
            let t = i as f32 / steps as f32;
            let a = start + (end - start) * t;
            c + vec2(a.cos(), a.sin()) * r
        })
        .collect();
    painter.add(Shape::line(pts, stroke));
    let tip = c + vec2(start.cos(), start.sin()) * r;
    painter.line_segment([tip, tip + vec2(0.0, -3.2)], stroke);
    painter.line_segment([tip, tip + vec2(3.2, 0.2)], stroke);
}

#[cfg(test)]
mod tests {
    use egui::{Pos2, Rect, vec2};
    use photocraft_engine::Session;

    use super::{
        DEFAULT_DOCK_WIDTH, DockHost, PRESET_CELL_H, PRESET_GRID_COLS, PRESET_GRID_GAP, PRESET_SCROLL_GUTTER, SPLIT_HANDLE_HEIGHT, SplitEvent,
        apply_split_drag, modified_badge_colors, preset_grid_layout, row_aligned_scroll_y, show_stacked_dock, star_color_on,
    };
    use crate::komaphone_presets::{DockSplits, PresetOverride};
    use crate::komaphone_workspace::control_rect;
    use crate::theme::{ThemeKind, Tokens, composite_over, contrast_ratio};
    use crate::{PhotocraftApp, Services};

    #[test]
    fn split_drag_updates_adjacent_pair_and_clamps_without_overflow() {
        let total = 560.0;
        let mins = [128.0, 152.0, 116.0];
        let mut splits = DockSplits::default();
        let initial = splits.resolve_heights(total, mins);

        assert!(apply_split_drag(&mut splits, total, initial, mins, SplitEvent::Drag(1000.0), SplitEvent::None));
        let after = splits.resolve_heights(total, mins);
        assert!((after[0] + after[1] + after[2] - total).abs() < 0.05);
        assert!(after[1] >= mins[1] - 0.05, "layers collapsed below min: {:?}", after);
        assert!((after[2] - initial[2]).abs() < 0.2, "dragging top handle must anchor brushes pane");

        assert!(apply_split_drag(&mut splits, total, after, mins, SplitEvent::Reset, SplitEvent::None));
        assert_eq!(splits, DockSplits::default());
    }

    #[test]
    fn stacked_dock_renders_all_three_panes_and_handles_without_overlap() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.komaphone.quick_wheel.recent_colors = vec![[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(DEFAULT_DOCK_WIDTH, 600.0));
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show_stacked_dock(&mut app, ui, DockHost::Studio, |_app, ui| {
                    ui.label("Layers stub");
                });
            });
        })
        .textures_delta
        .clear();

        let s0 = control_rect(&ctx, "dock.split.0").expect("split 0");
        let s1 = control_rect(&ctx, "dock.split.1").expect("split 1");
        assert!(s0.height() >= SPLIT_HANDLE_HEIGHT - 0.5);
        assert!(s1.top() > s0.bottom() + 100.0);
        assert!(control_rect(&ctx, "dock.recent.clear").is_some());
        assert!(control_rect(&ctx, "dock.recent.0").is_some());
        assert!(control_rect(&ctx, "dock.recent.2").is_some());
        assert!(control_rect(&ctx, "dock.recent.3").is_none());
        assert!(control_rect(&ctx, "dock.presets.filter").is_some());
        assert!(control_rect(&ctx, "dock.presets.search").is_some());
        assert!(control_rect(&ctx, "dock.preset.Hard Round").is_some());
        assert!(control_rect(&ctx, "dock.preset.Blender Basic").is_none());
    }

    #[test]
    fn star_color_meets_graphical_contrast_across_all_14_themes() {
        for kind in ThemeKind::ALL {
            let t = Tokens::for_kind(kind);
            for bg in [t.chrome, t.field, t.hover] {
                let c = star_color_on(&t, bg);
                assert!(contrast_ratio(c, bg) >= 3.0, "{kind:?}: star {c:?} on {bg:?} contrast {:.2}", contrast_ratio(c, bg));
            }
        }
    }

    #[test]
    fn modified_badge_colors_meet_wcag_aa_across_all_14_themes() {
        for kind in ThemeKind::ALL {
            let t = Tokens::for_kind(kind);
            let active_chrome_bg = composite_over(t.accent_soft, t.chrome);
            let active_card_bg = composite_over(t.accent_soft, t.card);
            for bg in [t.chrome, t.card, t.field, t.hover, active_chrome_bg, active_card_bg] {
                let (fill, _border, fg) = modified_badge_colors(&t, bg);
                assert!(contrast_ratio(fill, bg) >= 3.0, "{kind:?}: badge fill {fill:?} on {bg:?} contrast {:.2}", contrast_ratio(fill, bg));
                assert!(contrast_ratio(fg, fill) >= 4.5, "{kind:?}: badge text {fg:?} on {fill:?} contrast {:.2}", contrast_ratio(fg, fill));
            }
        }
    }

    #[test]
    fn row_aligned_scroll_y_snaps_to_clean_rows_and_keeps_target_visible() {
        let stride = PRESET_CELL_H + PRESET_GRID_GAP;
        for viewport_h in [60.0, 118.0, 165.0, 240.0] {
            for target_row in 0..12usize {
                let y = row_aligned_scroll_y(target_row, 12, stride, PRESET_GRID_GAP, viewport_h);
                assert!(y.is_finite() && y >= 0.0);
                let row_top = target_row as f32 * stride;
                let row_bottom = row_top + PRESET_CELL_H;
                assert!(row_top >= y - 0.5, "target row {target_row} top clipped above y={y} (viewport={viewport_h})");
                assert!(row_bottom <= y + viewport_h + 0.5, "target row {target_row} bottom clipped below y+vh (viewport={viewport_h})");
            }
        }
    }

    #[test]
    fn preset_grid_layout_uses_three_wider_columns_without_horizontal_overflow() {
        // Default 270 pt dock (254 pt inner width): 3 wider 79 pt tiles + scrollbar gutter.
        let default = preset_grid_layout(DEFAULT_DOCK_WIDTH - 16.0);
        assert_eq!(default.cols, PRESET_GRID_COLS);
        assert!((default.cell_w - 79.0).abs() <= 0.5, "expected ~79 pt wider tile, got {default:?}");
        let default_used = default.left_pad + default.cols as f32 * default.cell_w + (default.cols - 1) as f32 * PRESET_GRID_GAP;
        assert!(default_used <= DEFAULT_DOCK_WIDTH - 16.0 - PRESET_SCROLL_GUTTER + 0.01);

        // Minimum Studio sidebar (256 pt -> 240 pt inner): stays 3 wider columns without overflow.
        let min_studio = preset_grid_layout(256.0 - 16.0);
        assert_eq!(min_studio.cols, 3);
        assert!(min_studio.cell_w >= 72.0, "expected >=72 pt tile at min Studio dock, got {min_studio:?}");
        let min_used = min_studio.left_pad + min_studio.cols as f32 * min_studio.cell_w + (min_studio.cols - 1) as f32 * PRESET_GRID_GAP;
        assert!(min_used <= 240.0 - PRESET_SCROLL_GUTTER + 0.01);

        // Wide Studio sidebar (340 pt -> 324 pt inner): caps at 3 wider columns rather than returning to 4 cramped ones.
        let wide_studio = preset_grid_layout(340.0 - 16.0);
        assert_eq!(wide_studio.cols, 3);
        assert!(wide_studio.cell_w > default.cell_w);

        // Very narrow and hostile widths never panic, overflow, or return 0 columns.
        for avail_w in [200.0_f32, 140.0, 120.0, 80.0, 40.0, 0.0, -50.0, f32::NAN, f32::INFINITY] {
            let l = preset_grid_layout(avail_w);
            assert!((1..=PRESET_GRID_COLS).contains(&l.cols), "avail_w={avail_w} -> {l:?}");
            assert!(l.cell_w.is_finite() && l.cell_w >= 1.0);
            assert!(l.left_pad.is_finite() && l.left_pad >= 0.0);
            if avail_w.is_finite() && avail_w >= 1.0 {
                let used = l.left_pad + l.cols as f32 * l.cell_w + (l.cols - 1) as f32 * PRESET_GRID_GAP;
                assert!(used <= avail_w + 0.01, "horizontal overflow at avail_w={avail_w}: used={used}, {l:?}");
            }
        }
    }

    #[test]
    fn presets_pane_places_search_above_3col_grid_and_expands_reset_pill_when_modified() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.komaphone.dock.toggle_favorite("Hard Round");
        let _ = crate::komaphone_presets::select_preset(&mut app, "Hard Round", false);
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(DEFAULT_DOCK_WIDTH, 720.0));
        let run_once = |app: &mut PhotocraftApp| {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show_stacked_dock(app, ui, DockHost::Studio, |_app, ui| {
                        ui.label("Layers stub");
                    });
                });
            });
            out.textures_delta.clear();
            out.shapes
        };

        let _ = run_once(&mut app);
        let search = control_rect(&ctx, "dock.presets.search").expect("search");
        let filter = control_rect(&ctx, "dock.presets.filter").expect("filter");
        let first_tile = control_rect(&ctx, "dock.preset.Hard Round").expect("first tile");
        assert!(search.bottom() < first_tile.top(), "UDB-11: search ({search:?}) must sit above preset grid ({first_tile:?})");
        assert!(filter.bottom() < first_tile.top(), "filter ({filter:?}) must sit above preset grid ({first_tile:?})");

        // RSUP-11: Verify 3 wider columns on row 0 and 4th preset wrapping onto row 1,
        // with zero horizontal overflow outside the dock screen bounds.
        let non_blenders: Vec<String> =
            app.session.tools.presets.iter().filter(|p| !crate::komaphone_workspace::is_blender_preset(p)).take(6).map(|p| p.name.clone()).collect();
        let row0: Vec<Rect> = non_blenders[..3].iter().map(|n| control_rect(&ctx, &format!("dock.preset.{n}")).expect("row0 tile")).collect();
        let row1_first = control_rect(&ctx, &format!("dock.preset.{}", non_blenders[3])).expect("row1 first tile");
        assert_eq!(row0.len(), 3);
        for pair in row0.windows(2) {
            assert!((pair[0].top() - pair[1].top()).abs() < 0.5, "row 0 tiles must share top: {row0:?}");
            assert!(pair[0].right() < pair[1].left(), "row 0 tiles must not overlap: {row0:?}");
        }
        for r in &row0 {
            assert!(r.width() >= 76.0 && r.width() <= 82.0, "RSUP-11: expected wider 3-col tile (~79 pt), got {r:?}");
            assert!(r.left() >= screen.left() && r.right() <= screen.right(), "tile overflowed dock bounds: {r:?} vs {screen:?}");
        }
        assert!(row1_first.top() > row0[0].bottom(), "4th preset must wrap onto row 1: {row1_first:?} vs {row0:?}");
        assert!((row1_first.left() - row0[0].left()).abs() < 0.5, "row 1 col 0 must align with row 0 col 0");

        // Clean state: reset is compact disabled icon (20 pt wide).
        let clean_reset = control_rect(&ctx, "dock.presets.reset").expect("clean reset");
        assert!(clean_reset.width() <= 22.0, "clean reset should stay compact icon: {clean_reset:?}");

        // Modified + favorited + 4-digit brush size state: reset expands into visible labeled Reset pill,
        // full `Mod` badge renders cleanly between size text and favorite star with zero overlap.
        app.ui.komaphone.dock.overrides.insert("Hard Round".into(), PresetOverride { size: Some(1200.0), opacity: Some(0.5), ..Default::default() });
        let shapes = run_once(&mut app);
        let mod_reset = control_rect(&ctx, "dock.presets.reset").expect("modified reset pill");
        assert!(mod_reset.width() >= 48.0, "modified reset should expand into labeled Reset pill: {mod_reset:?}");
        let mut texts: Vec<(String, Rect)> = Vec::new();
        fn collect(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
            match shape {
                egui::Shape::Text(t) => out.push((t.galley.text().to_owned(), t.visual_bounding_rect())),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        shapes.iter().for_each(|cs| collect(&cs.shape, &mut texts));
        let size_rect = texts.iter().find(|(t, r)| t == "1200" && first_tile.intersects(*r)).map(|(_, r)| *r).expect("size text inside Hard Round tile");
        let mod_rect = texts.iter().find(|(t, r)| t == "Mod" && first_tile.intersects(*r)).map(|(_, r)| *r).expect("Mod badge inside Hard Round tile");
        assert!(size_rect.right() < mod_rect.left(), "size text ({size_rect:?}) must not overlap Mod badge ({mod_rect:?})");
        assert!(mod_rect.right() <= first_tile.right() - 11.0, "Mod badge ({mod_rect:?}) must stay clear of favorite star in {first_tile:?}");
        assert!(texts.iter().any(|(t, _)| t == "Reset"), "modified active preset must render visible Reset pill: {texts:?}");

        // RSUP-11 label legibility: multi-word preset families remain clearly distinguishable in 3 wider columns.
        let mut check_family = |query: &str, expected_distinct: &[&str]| {
            app.ui.komaphone.dock.search = query.into();
            let fam_shapes = run_once(&mut app);
            let mut fam_texts = Vec::new();
            fam_shapes.iter().for_each(|cs| collect(&cs.shape, &mut fam_texts));
            let rendered_labels: Vec<String> = expected_distinct
                .iter()
                .map(|name| {
                    let tile = control_rect(&ctx, &format!("dock.preset.{name}")).unwrap_or_else(|| panic!("missing tile `{name}` for query `{query}`"));
                    fam_texts
                        .iter()
                        .find(|(_, r)| tile.intersects(*r) && r.center().y > tile.center().y)
                        .map(|(t, _)| t.clone())
                        .unwrap_or_else(|| panic!("missing caption inside `{name}` tile ({tile:?})"))
                })
                .collect();
            for i in 0..rendered_labels.len() {
                for j in (i + 1)..rendered_labels.len() {
                    assert_ne!(
                        rendered_labels[i], rendered_labels[j],
                        "RSUP-11: presets `{}` and `{}` collided onto identical truncated label `{}`",
                        expected_distinct[i], expected_distinct[j], rendered_labels[i]
                    );
                }
            }
        };
        check_family("Halftone", &["Halftone Dots", "Halftone Screen"]);
        check_family("Watercolor", &["Watercolor Wet Edges", "Watercolor Wash"]);
        check_family("Hard Round", &["Hard Round", "Hard Round Fine"]);
    }
}
