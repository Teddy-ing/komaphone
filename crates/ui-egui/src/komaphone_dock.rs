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
//! 5. **Brush Presets** pane (header with favorite/tags/reset actions, category & custom-tag
//!    filter dropdown, virtualized scrollable thumbnail grid reusing [`brush_preview`], and
//!    bottom search bar with vector `×` clear button).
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
use crate::komaphone_presets::{DockSplits, MAX_TAG_CHARS, PresetFilter, filter_options, reset_preset, select_preset};
use crate::komaphone_quick_wheel::{QuickWheelTarget, RECENT_COLOR_LIMIT, apply_foreground_color, clear_recent_colors, colors_close, record_recent_color};
use crate::komaphone_studio::{ButtonState, attach_tooltip, paint_segment, rgb_to_bytes, studio_hex_rgb_readout};
use crate::komaphone_workspace::{forget_rect, forget_rects, hides_blender_ui, is_blender_preset, remember, remember_rect};
use crate::state::ColorPanelMode;
use crate::theme::{self, Tokens, composite_over, contrast_ratio};
use crate::{PhotocraftApp, brush_preview, brushes_tab, icons, panels, widgets};

/// Shared default right-dock width across Solo/Party Studio and Shared Canvas.
pub const DEFAULT_DOCK_WIDTH: f32 = 270.0;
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

const PRESET_CELL_W: f32 = 56.0;
const PRESET_CELL_H: f32 = 54.0;
const PRESET_GRID_GAP: f32 = 4.0;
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
}

fn presets_pane(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    ui.spacing_mut().item_spacing.y = 3.0;
    let hide_blenders = hides_blender_ui(app);
    let active_preset = app
        .session
        .tools
        .current_preset
        .as_deref()
        .and_then(|name| app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name) && (!hide_blenders || !is_blender_preset(p))))
        .map(|p| p.name.clone());

    let matched = app.ui.komaphone.dock.filtered_indices(&app.session.tools.presets, hide_blenders);
    let is_filtered = app.ui.komaphone.dock.filter != PresetFilter::All || !app.ui.komaphone.dock.search.trim().is_empty();

    let mut actions: Vec<PresetAction> = Vec::new();
    presets_header(app, ui, active_preset.as_deref(), is_filtered.then_some(matched.len()), tokens, &mut actions);
    presets_filter_row(app, ui, hide_blenders, tokens);

    let grid_h = (ui.available_height() - SEARCH_ROW_H - 4.0).max(24.0);
    let grid_w = ui.available_width().max(80.0);
    let (grid_rect, _) = ui.allocate_exact_size(vec2(grid_w, grid_h), Sense::hover());
    {
        let mut grid_ui = ui.new_child(UiBuilder::new().max_rect(grid_rect).layout(Layout::top_down(Align::Min)));
        grid_ui.set_clip_rect(grid_ui.clip_rect().intersect(grid_rect));
        presets_grid(app, &mut grid_ui, &matched, active_preset.as_deref(), tokens, &mut actions);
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

    presets_search_row(app, ui, tokens);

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
        }
    }
}

fn presets_header(
    app: &mut PhotocraftApp,
    ui: &mut Ui,
    active_preset: Option<&str>,
    filtered_count: Option<usize>,
    tokens: &Tokens,
    actions: &mut Vec<PresetAction>,
) {
    let has_active = active_preset.is_some();
    let is_fav = active_preset.is_some_and(|n| app.ui.komaphone.dock.is_favorite(n));
    let has_override = active_preset.is_some_and(|n| app.ui.komaphone.dock.has_override(n));

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        let title = match filtered_count {
            Some(n) => format!("Brush Presets ({n})"),
            None => "Brush Presets".to_owned(),
        };
        ui.add(egui::Label::new(RichText::new(title).font(theme::semibold(11.5)).color(tokens.text)).selectable(false).truncate());

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;

            // Reset preset button
            let reset_enabled = has_override;
            let (reset_rect, reset_resp) =
                ui.allocate_exact_size(vec2(HEADER_ICON_SIDE, HEADER_ICON_SIDE), if reset_enabled { Sense::click() } else { Sense::hover() });
            paint_header_icon_chrome(ui, reset_rect, &reset_resp, false, reset_enabled, tokens);
            let reset_ink = if !reset_enabled {
                tokens.text_faint
            } else if reset_resp.hovered() {
                tokens.text
            } else {
                tokens.icon
            };
            paint_reset_icon(ui.painter(), reset_rect, reset_ink);
            reset_resp.widget_info(|| WidgetInfo::labeled(Role::Button, reset_enabled, "Reset active brush preset"));
            let reset_tip = match active_preset {
                Some(name) if reset_enabled => format!("Reset {name} to default settings"),
                Some(_) => "Preset uses default settings".to_owned(),
                None => "Select a preset to reset".to_owned(),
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
            let tag_resp = attach_tooltip(tag_resp, "Tags & favorite for active preset", true);
            remember(ui, "dock.presets.tagMenu", &tag_resp);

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
                    ui.set_width(204.0);
                    tags_popover_body(app, ui, active_preset, tokens, actions);
                });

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

fn tags_popover_body(app: &mut PhotocraftApp, ui: &mut Ui, active_preset: Option<&str>, tokens: &Tokens, actions: &mut Vec<PresetAction>) {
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

    if let Some(name) = active_preset {
        let has_ov = app.ui.komaphone.dock.has_override(name);
        widgets::hairline(ui);
        let btn = ui.add_enabled(has_ov, egui::Button::new("Reset preset"));
        if btn.clicked() {
            actions.push(PresetAction::Reset(name.to_owned()));
            ui.close();
        }
    }
}

fn presets_filter_row(app: &mut PhotocraftApp, ui: &mut Ui, hide_blenders: bool, _tokens: &Tokens) {
    let options = filter_options(&app.session.tools.presets, &app.ui.komaphone.dock, hide_blenders);
    let refs: Vec<(PresetFilter, &str)> = options.iter().map(|(f, s)| (f.clone(), s.as_str())).collect();
    let width = ui.available_width().max(80.0);
    let resp = ui
        .allocate_ui_with_layout(vec2(width, FILTER_ROW_H), Layout::left_to_right(Align::Center), |ui| {
            widgets::dropdown_literal(ui, "komaphone-dock-preset-filter", "Brush preset category filter", &mut app.ui.komaphone.dock.filter, &refs, width);
        })
        .response;
    remember(ui, "dock.presets.filter", &resp);
}

fn presets_grid(app: &mut PhotocraftApp, ui: &mut Ui, matched: &[usize], active_preset: Option<&str>, tokens: &Tokens, actions: &mut Vec<PresetAction>) {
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

    let inner_w = (ui.available_width() - 8.0).max(PRESET_CELL_W);
    let (left_pad, cols) = brushes_tab::grid_columns(inner_w, PRESET_CELL_W, 0.0, PRESET_GRID_GAP);
    let row_count = matched.len().div_ceil(cols);
    let stride = PRESET_CELL_H + PRESET_GRID_GAP;
    let all_tags = app.ui.komaphone.dock.sorted_tags();

    // TBF-03-EW: auto-scroll the presets grid whenever `active_preset` changes so the selected
    // brush tile stays in view without fighting manual scrolling on subsequent frames.
    let scroll_track_id = egui::Id::unique("komaphone-dock-presets-last-active");
    let prev_active = ui.data(|d| d.get_temp::<Option<String>>(scroll_track_id)).flatten();
    let active_changed = match (prev_active.as_deref(), active_preset) {
        (Some(prev), Some(cur)) => !prev.eq_ignore_ascii_case(cur),
        (None, Some(_)) => true,
        _ => false,
    };
    ui.data_mut(|d| d.insert_temp::<Option<String>>(scroll_track_id, active_preset.map(str::to_owned)));
    let target_scroll_y = if active_changed
        && let Some(cur) = active_preset
        && let Some(pos) = matched.iter().position(|&idx| app.session.tools.presets.get(idx).is_some_and(|p| p.name.eq_ignore_ascii_case(cur)))
    {
        // `ScrollArea::show_rows` spaces rows by `stride + ui.spacing().item_spacing.y`.
        let row_spacing = ui.spacing().item_spacing.y;
        let row_stride = stride + row_spacing;
        let target_row = pos / cols;
        let viewport_h = ui.available_height().max(row_stride);
        let content_h = (row_count as f32 * row_stride - row_spacing).max(0.0);
        let centered = (target_row as f32 + 0.5) * row_stride - viewport_h * 0.5;
        Some(centered.clamp(0.0, (content_h - viewport_h).max(0.0)))
    } else {
        None
    };

    let mut scroll = egui::ScrollArea::vertical().id_salt("komaphone-dock-presets-grid").auto_shrink([false, false]);
    if let Some(y) = target_scroll_y {
        scroll = scroll.vertical_scroll_offset(y);
    }
    scroll.show_rows(ui, stride, row_count, |ui, row_range| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        for row in row_range {
            let start = row * cols;
            let end = (start + cols).min(matched.len());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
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
                    let ov_summary =
                        app.ui.komaphone.dock.override_for(&preset.name).filter(|o| !o.is_empty()).map(crate::komaphone_presets::PresetOverride::summary);
                    let has_ov = ov_summary.is_some();
                    let eff_size = app.ui.komaphone.dock.effective_size(preset);
                    let assigned = app.ui.komaphone.dock.tags_for(&preset.name);
                    preset_tile(
                        ui,
                        preset,
                        TileFlags {
                            active: is_active,
                            favorite: is_fav,
                            modified: has_ov,
                            effective_size: eff_size,
                            scroll_into_view: is_active && active_changed,
                        },
                        ov_summary.as_deref(),
                        assigned,
                        &all_tags,
                        tokens,
                        actions,
                    );
                }
            });
            ui.add_space(PRESET_GRID_GAP);
        }
    });
}

#[derive(Clone, Copy)]
struct TileFlags {
    active: bool,
    favorite: bool,
    modified: bool,
    effective_size: f32,
    scroll_into_view: bool,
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
    let (rect, resp) = ui.allocate_exact_size(vec2(PRESET_CELL_W, PRESET_CELL_H), Sense::click());
    if flags.scroll_into_view {
        resp.scroll_to_me(Some(Align::Center));
    }
    resp.widget_info(|| WidgetInfo::selected(Role::Button, true, flags.active, &preset.name));
    let clip = ui.clip_rect();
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

        let size_str = format!("{}", flags.effective_size.round().clamp(1.0, 5000.0) as i32);
        let size_galley = p.layout_no_wrap(size_str, theme::mono(8.5), meta_ink);
        let size_w = size_galley.size().x;
        p.galley(pos2(rect.left() + 3.0, rect.top() + 2.0), size_galley, meta_ink);
        if flags.modified {
            let dot_color = if contrast_ratio(tokens.accent, base_bg) >= 3.0 { tokens.accent } else { fg_ink };
            p.circle_filled(pos2(rect.left() + 7.5 + size_w, rect.top() + 6.5), 2.0, dot_color);
        }
        if flags.favorite {
            let star_ink = star_color_on(tokens, base_bg);
            paint_star_icon(p, pos2(rect.right() - 7.5, rect.top() + 7.5), 4.2, true, star_ink);
        }

        let stroke_tex = brush_preview::stroke_texture(ui.ctx(), &format!("koma-dock-stroke:{}", preset.name), &preset.brush, 96, 40, fg_ink);
        let stroke_rect = Rect::from_min_max(pos2(rect.left() + 3.0, rect.top() + 12.0), pos2(rect.right() - 3.0, rect.bottom() - 15.0));
        if stroke_rect.is_positive() {
            p.image(stroke_tex.id(), stroke_rect, full_uv(), Color32::WHITE);
        }

        let name_color = if flags.active { fg_ink } else { meta_ink };
        let galley = crate::tab_strip::elided(ui, &preset.name, FontId::proportional(9.0), name_color, PRESET_CELL_W - 6.0);
        let tx = (rect.center().x - galley.size().x * 0.5).max(rect.left() + 3.0);
        let ty = rect.bottom() - galley.size().y - 2.0;
        p.galley(pos2(tx, ty), galley, name_color);
    }

    let mut tip = format!("{}\n{} · {:.0} px", preset.name, if preset.group.is_empty() { "General" } else { &preset.group }, flags.effective_size);
    if flags.modified {
        if let Some(summary) = override_summary.filter(|s| !s.is_empty()) {
            tip.push_str("\nModified: ");
            tip.push_str(summary);
        } else {
            tip.push_str(" · Modified");
        }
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
    });
}

fn presets_search_row(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, SEARCH_ROW_H), Sense::hover());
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

    use super::{DEFAULT_DOCK_WIDTH, DockHost, SPLIT_HANDLE_HEIGHT, SplitEvent, apply_split_drag, show_stacked_dock, star_color_on};
    use crate::komaphone_presets::DockSplits;
    use crate::komaphone_workspace::control_rect;
    use crate::theme::{ThemeKind, Tokens, contrast_ratio};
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
}
