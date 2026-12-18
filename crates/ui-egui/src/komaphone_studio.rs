//! Studio Mode drawing chrome for Komaphone.
//!
//! Styled in Krita 5's authentic matte neutral desktop grammar via [`theme::Tokens`]: flat
//! neutral surfaces, crisp 1 px dividers and borders, modest 3-4 px corners, restrained accent
//! highlights. All drawing, brush, color, and layer mutations cross the existing engine command
//! seam.

use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Layout, Margin, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
    pos2, vec2,
};
use photocraft_paint::{BrushSettings, MAX_BRUSH_SIZE, TipShape};
use serde_json::{Value, json};

use crate::canvas::{ViewXform, paint_target};
use crate::komaphone_dock::{self, DockHost};
use crate::komaphone_workspace::{TOOLS, editing_in_progress, forget_rect, forget_rects, layers, remember, sanitize_komaphone_brush};
use crate::theme::{self, Tokens};
use crate::{PhotocraftApp, Tool, icons, menus, panels, widgets};

const CONTROL_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const CONTROL_HEIGHT: f32 = 24.0;

const STUDIO_RAIL_WIDTH: f32 = 50.0;
const STUDIO_OPTIONS_HEIGHT: f32 = 38.0;
const STUDIO_SIDEBAR_WIDTH: f32 = komaphone_dock::DEFAULT_DOCK_WIDTH;
const STUDIO_RAIL_PAD_X: i8 = 5;
const STUDIO_RAIL_PAD_Y: i8 = 6;
const STUDIO_TOOL_W: f32 = 34.0;
const STUDIO_TOOL_H: f32 = 25.0;
const STUDIO_TOOL_GAP: f32 = 2.0;
const STUDIO_SEP_PAD: f32 = 3.0;
const STUDIO_ACTION_W: f32 = 18.0;
const STUDIO_ACTION_H: f32 = 20.0;
const STUDIO_ACTION_GAP: f32 = 2.0;
const STUDIO_CHIPS_MIN_GAP: f32 = 8.0;
const STUDIO_CHIPS_HEIGHT: f32 = 44.0;

const SLIDER_MAX_BRUSH_SIZE: f32 = 500.0;
const DEFAULT_BRUSH_SIZE: f32 = 20.0;

const STUDIO_ONLY_IDS: &[&str] = &[
    "studio.color.fg",
    "studio.color.bg",
    "studio.color.swap",
    "studio.brush.mode",
    "studio.brush.size",
    "studio.brush.opacity",
    "studio.brush.hardness",
    "studio.brush.smoothing",
    "studio.sidebar.color",
    "studio.sidebar.swatches",
    "studio.sidebar.colorMode",
    "brush.settings",
];

const STUDIO_ONLY_TOOL_IDS: &[&str] = &[
    "tool.Select",
    "tool.Lasso",
    "tool.Move",
    "tool.Rectangle",
    "tool.Ellipse",
    "tool.Line",
    "tool.Text",
    "tool.Zoom",
    "edit.freeTransform",
    "select.deselect",
    "view.fitOnScreen",
    "view.actualPixels",
];

#[derive(Clone, Copy)]
struct SliderSpec {
    label: &'static str,
    min: f32,
    max: f32,
    curve: Option<f32>,
    reset: Option<f32>,
    wheel_step: Option<f32>,
    enabled: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct ButtonState {
    pub(crate) selected: bool,
    pub(crate) enabled: bool,
}

/// Minimum height needed by [`studio_tools_rail`] to fit all 14 tools, the 2x2 action grid,
/// and the bottom FG/BG + Swap swatches without scrolling or clipping (including `item_spacing`).
#[cfg(test)]
const fn studio_tools_rail_min_height() -> f32 {
    let pad_y = (STUDIO_RAIL_PAD_Y as f32) * 2.0;
    let tool_count = TOOLS.len() as f32;
    let tools_h = tool_count * (STUDIO_TOOL_H + STUDIO_TOOL_GAP);
    let sep_h = STUDIO_SEP_PAD + 1.0 + STUDIO_TOOL_GAP + STUDIO_SEP_PAD;
    let actions_h = (2.0 * STUDIO_ACTION_H + STUDIO_ACTION_GAP) + STUDIO_TOOL_GAP;
    pad_y + tools_h + sep_h + actions_h + STUDIO_CHIPS_MIN_GAP + STUDIO_CHIPS_HEIGHT
}

/// Studio Mode's 50 px left SVG icon rail: all 14 curated tools, a 2x2 grid of transform/view
/// icons, and pinned overlapping FG/BG color swatches with a painted swap-arrows control.
pub fn studio_tools_rail(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(STUDIO_RAIL_PAD_X, STUDIO_RAIL_PAD_Y);
    egui::Panel::left("komaphone-tools").exact_size(STUDIO_RAIL_WIDTH).resizable(false).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin)).show(
        ui,
        |ui| {
            paint_vertical_panel_edge(ui, margin, true, tokens.separator);
            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, STUDIO_TOOL_GAP);
                for &(tool, label) in TOOLS {
                    let selected = app.ui.tool == tool;
                    let resp = paint_icon_button(
                        ui,
                        vec2(STUDIO_TOOL_W, STUDIO_TOOL_H),
                        icons::tool_icon(tool),
                        16.0,
                        ButtonState { selected, enabled: true },
                        &tokens,
                    );
                    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, tool.label()));
                    let resp = attach_tooltip(resp, tool.label(), true);
                    remember(ui, &format!("tool.{label}"), &resp);
                    if resp.clicked() {
                        crate::tool_memory::select(app, tool);
                    }
                }

                ui.add_space(STUDIO_SEP_PAD);
                widgets::hairline(ui);
                ui.add_space(STUDIO_SEP_PAD);
                studio_rail_actions(app, ui, &tokens);

                let spacer = (ui.available_height() - STUDIO_CHIPS_HEIGHT).max(STUDIO_CHIPS_MIN_GAP);
                ui.add_space(spacer);
                studio_color_chips(app, ui, &tokens);
            });
        },
    );
}

fn studio_rail_actions(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let grid_w = STUDIO_ACTION_W * 2.0 + STUDIO_ACTION_GAP;
    let grid_h = STUDIO_ACTION_H * 2.0 + STUDIO_ACTION_GAP;
    let (grid_rect, _) = ui.allocate_exact_size(vec2(grid_w, grid_h), Sense::hover());

    let cells = [
        (0, 0, "edit.freeTransform", Some("scaling"), "Free Transform"),
        (1, 0, "select.deselect", Some("x"), "Deselect"),
        (0, 1, "view.fitOnScreen", Some("maximize-2"), "Fit view"),
        (1, 1, "view.actualPixels", None, "Actual pixels (100%)"),
    ];
    for (col, row, id, icon_name, label) in cells {
        let x = grid_rect.left() + (col as f32) * (STUDIO_ACTION_W + STUDIO_ACTION_GAP);
        let y = grid_rect.top() + (row as f32) * (STUDIO_ACTION_H + STUDIO_ACTION_GAP);
        let rect = Rect::from_min_size(pos2(x, y), vec2(STUDIO_ACTION_W, STUDIO_ACTION_H));
        let enabled = menus::is_enabled(app, id);
        let resp = ui.interact(rect, ui.scope_id().with(("studio-action", id)), if enabled { Sense::click() } else { Sense::hover() });
        if ui.is_rect_visible(rect) {
            let (fill, stroke, ink) = icon_button_colors(&resp, false, enabled, tokens);
            if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
                ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, stroke, StrokeKind::Inside);
            }
            if let Some(name) = icon_name {
                icons::paint(ui, rect, name, 12.0, ink);
            } else {
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, "1:1", theme::mono(8.5), ink);
            }
        }
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
        let resp = attach_tooltip(resp, label, enabled);
        remember(ui, id, &resp);
        if enabled && resp.clicked() {
            invoke_status(app, ui.ctx(), id, json!({}));
        }
    }
}

fn studio_color_chips(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let chip = 18.0;
    let step = 10.0;
    let group = chip + step;
    let (rect, _) = ui.allocate_exact_size(vec2(32.0, STUDIO_CHIPS_HEIGHT), Sense::hover());
    let left = (rect.center().x - group * 0.5).round();
    let swap_rect = Rect::from_min_size(pos2(left + group - 13.0, rect.top()), vec2(13.0, 13.0));
    let fg_rect = Rect::from_min_size(pos2(left, rect.top() + 16.0), vec2(chip, chip));
    let bg_rect = fg_rect.translate(vec2(step, step));

    // Interact background first so foreground receives clicks on the overlapping corner.
    let bg_resp = ui.interact(bg_rect, ui.scope_id().with("studio-bg-chip"), Sense::click());
    let fg_resp = ui.interact(fg_rect, ui.scope_id().with("studio-fg-chip"), Sense::click());
    let swap_resp = ui.interact(swap_rect, ui.scope_id().with("studio-swap-chip"), Sense::click());

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let radius = CornerRadius::same(2);
        let paint_chip = |r: Rect, color: Color32| {
            p.rect_filled(r, radius, color);
            p.rect_stroke(r, radius, Stroke::new(1.0, tokens.text.gamma_multiply(0.9)), StrokeKind::Inside);
            p.rect_stroke(r, radius, Stroke::new(1.0, tokens.field_border), StrokeKind::Outside);
        };
        paint_chip(bg_rect, rgba_to_color32(app.session.tools.background));
        p.rect_filled(fg_rect.expand(1.5), CornerRadius::same(3), tokens.chrome);
        paint_chip(fg_rect, rgba_to_color32(app.session.tools.foreground));

        if swap_resp.hovered() {
            p.rect_filled(swap_rect.expand(2.0), CornerRadius::same(CHIP_RADIUS), tokens.hover);
        }
        let swap_ink = if swap_resp.hovered() { tokens.text } else { tokens.icon };
        crate::swap_arrow::paint(p, swap_rect.min, swap_ink);
    }

    fg_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tl!("Set foreground color")));
    bg_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tl!("Set background color")));
    swap_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tl!("Swap colours (X)")));
    let fg_resp = attach_tooltip(fg_resp, tl!("Set foreground color"), true);
    let bg_resp = attach_tooltip(bg_resp, tl!("Set background color"), true);
    let swap_resp = attach_tooltip(swap_resp, tl!("Swap colours (X)"), true);

    remember(ui, "studio.color.fg", &fg_resp);
    remember(ui, "studio.color.bg", &bg_resp);
    remember(ui, "studio.color.swap", &swap_resp);

    if fg_resp.clicked() {
        app.ui.color_panel.background = false;
        crate::color_picker_ui::open(app, "foreground");
    } else if bg_resp.clicked() {
        app.ui.color_panel.background = true;
        crate::color_picker_ui::open(app, "background");
    } else if swap_resp.clicked() && app.run("tools.swapColors", json!({})).is_ok() {
        crate::type_tool::foreground_changed(app);
    }
}

/// Studio Mode's 38 px single-row brush options bar.
pub fn studio_options_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(10, 0);
    egui::Panel::top("komaphone-brush-options").exact_size(STUDIO_OPTIONS_HEIGHT).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin)).show(
        ui,
        |ui| {
            let bar_w = ui.max_rect().width();
            paint_bottom_panel_edge(ui, margin, tokens.separator);
            crate::paint_mouse::sync_tool_brush(app);
            if !editing_in_progress(app) {
                sanitize_komaphone_brush(app);
            }
            let before = app.session.tools.brush.clone();
            let mut brush = before.clone();

            egui::ScrollArea::horizontal().id_salt("komaphone-studio-options-scroll").auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    studio_preset_button(app, ui, &tokens);
                    widgets::vline(ui, 18.0);
                    studio_mode_control(app, ui, bar_w, &mut brush, &tokens);
                    studio_size_control(ui, &mut brush.size, &tokens);
                    widgets::vline(ui, 18.0);
                    studio_opacity_control(ui, &mut brush.opacity, &tokens);
                    studio_standard_brush_controls(ui, app.ui.tool, &mut brush, &tokens);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let open = app.ui.panels.brush_settings;
                        let label = brush_settings_label(bar_w);
                        let tip = if open { "Close Brush Settings (F5)" } else { "Open Brush Settings (F5)" };
                        let f5 = paint_pill_button(ui, label, open, true, &tokens);
                        f5.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, open, "Brush Settings"));
                        let f5 = attach_tooltip(f5, tip, true);
                        remember(ui, "brush.settings", &f5);
                        if f5.clicked() {
                            app.ui.panels.brush_settings = !open;
                        }
                    });
                });
            });

            crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
        },
    );
}

fn brush_settings_label(bar_width: f32) -> &'static str {
    if bar_width >= 960.0 {
        "Brush Settings (F5)"
    } else if bar_width >= 820.0 {
        "Brush Settings"
    } else {
        "Settings"
    }
}

fn studio_preset_button(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let label = app.session.tools.current_preset.as_deref().unwrap_or("Brush");
    let resp = paint_dropdown_pill(ui, label, 130.0, false, tokens);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Brush presets"));
    let resp = attach_tooltip(resp, &format!("Brush preset: {label}"), true);
    remember(ui, "brush.presets", &resp);
    if resp.clicked() {
        crate::brush_picker::open(&mut app.ui, ui.ctx(), [resp.rect.left(), resp.rect.bottom()]);
    }
}

fn studio_mode_control(app: &mut PhotocraftApp, ui: &mut Ui, bar_w: f32, brush: &mut BrushSettings, tokens: &Tokens) {
    if !matches!(app.ui.tool, Tool::Brush | Tool::Pencil | Tool::Line) {
        forget_rect(ui.ctx(), "studio.brush.mode");
        return;
    }
    if bar_w >= 1120.0 {
        ui.label(RichText::new("Mode").size(11.5).color(tokens.text_dim));
    }
    let held = app.held_erase;
    let clear = if app.ui.tool == Tool::Pencil { &mut app.ui.tool_options.pencil_clear } else { &mut app.ui.tool_options.brush_clear };
    let resp = ui
        .scope(|ui| {
            panels::paint_mode_dropdown_width(ui, "studio-brush-mode", brush, clear, held, 92.0);
        })
        .response
        .on_hover_text("Brush blend mode");
    remember(ui, "studio.brush.mode", &resp);
    widgets::vline(ui, 18.0);
}

fn studio_size_control(ui: &mut Ui, size: &mut f32, tokens: &Tokens) {
    ui.label(RichText::new("Size").size(11.5).color(tokens.text_dim));
    let spec = SliderSpec {
        label: "Brush size",
        min: 1.0,
        max: SLIDER_MAX_BRUSH_SIZE,
        curve: Some(3.0),
        reset: Some(DEFAULT_BRUSH_SIZE),
        wheel_step: Some(1.0),
        enabled: true,
    };
    let resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-size"), 78.0, size, spec, tokens);
    remember(ui, "studio.brush.size", &resp);
    widgets::compact_value_field(ui, size, 1.0..=MAX_BRUSH_SIZE, "", 46.0, 22.0).accessible_name("Brush size value");
    ui.label(RichText::new("px").size(11.0).color(tokens.text_dim));
}

fn studio_opacity_control(ui: &mut Ui, opacity: &mut f32, tokens: &Tokens) {
    ui.label(RichText::new("Opac").size(11.5).color(tokens.text_dim));
    let spec = SliderSpec { label: "Brush opacity", min: 0.0, max: 1.0, curve: None, reset: Some(1.0), wheel_step: Some(0.02), enabled: true };
    let resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-opacity"), 64.0, opacity, spec, tokens);
    remember(ui, "studio.brush.opacity", &resp);
    let mut pct = opacity.clamp(0.0, 1.0) * 100.0;
    if widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 46.0, 22.0).accessible_name("Brush opacity value").changed() {
        *opacity = (pct / 100.0).clamp(0.0, 1.0);
    }
}

fn studio_standard_brush_controls(ui: &mut Ui, tool: Tool, brush: &mut BrushSettings, tokens: &Tokens) {
    if tool != Tool::Pencil && matches!(brush.tip, TipShape::Round) {
        widgets::vline(ui, 18.0);
        ui.label(RichText::new("Hard").size(11.5).color(tokens.text_dim));
        let spec = SliderSpec { label: "Brush hardness", min: 0.0, max: 1.0, curve: None, reset: Some(1.0), wheel_step: Some(0.05), enabled: true };
        let resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-hard"), 54.0, &mut brush.hardness, spec, tokens);
        remember(ui, "studio.brush.hardness", &resp);
        let mut pct = brush.hardness.clamp(0.0, 1.0) * 100.0;
        if widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 42.0, 22.0).accessible_name("Brush hardness value").changed() {
            brush.hardness = (pct / 100.0).clamp(0.0, 1.0);
        }
    } else {
        forget_rect(ui.ctx(), "studio.brush.hardness");
    }

    if tool == Tool::Line {
        forget_rect(ui.ctx(), "studio.brush.smoothing");
        widgets::vline(ui, 18.0);
        ui.label(RichText::new("Draws on active layer · Shift: 45°").size(11.0).color(tokens.accessible_meta_on(tokens.chrome)));
        return;
    }

    widgets::vline(ui, 18.0);
    ui.label(RichText::new("Smooth").size(11.5).color(tokens.text_dim));
    let mut amount = if brush.smoothing.enabled { brush.smoothing.amount.clamp(0.0, 1.0) } else { 0.0 };
    let spec = SliderSpec { label: "Brush smoothing", min: 0.0, max: 1.0, curve: None, reset: Some(0.0), wheel_step: Some(0.05), enabled: true };
    let smooth_resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-smooth"), 54.0, &mut amount, spec, tokens);
    let mut smooth_changed = smooth_resp.changed();
    remember(ui, "studio.brush.smoothing", &smooth_resp);
    let mut pct = amount * 100.0;
    if widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 42.0, 22.0).accessible_name("Brush smoothing value").changed() {
        amount = (pct / 100.0).clamp(0.0, 1.0);
        smooth_changed = true;
    }
    if smooth_changed {
        brush.smoothing.enabled = amount > 0.0;
        brush.smoothing.amount = amount;
    }
}

/// Studio Mode's 284 px resizable right dock using the shared Krita-style 3-pane vertical stack:
/// Color (+ vertical recent colors) → Layers → Brush Presets.
pub fn studio_sidebar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = widgets::body_margin(tokens.pro);
    egui::Panel::right("komaphone-sidebar")
        .default_size(STUDIO_SIDEBAR_WIDTH)
        .min_size(256.0)
        .max_size(340.0)
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin))
        .show(ui, |ui| {
            paint_vertical_panel_edge(ui, margin, false, tokens.separator);
            komaphone_dock::show_stacked_dock(app, ui, DockHost::Studio, |app, ui| {
                layers(app, ui);
            });
        });
}

/// True when `tool` should paint straight raster lines directly onto the active layer
/// (Komaphone Solo/Party Workroom only; `Advanced` retains PhotoCraft's vector Line tool).
pub(crate) fn is_raster_line_tool(app: &PhotocraftApp, tool: Tool) -> bool {
    app.ui.komaphone.enabled && !app.ui.world.open && !app.ui.canvas.open && tool == Tool::Line
}

/// Computes the raster line endpoint in document coordinates, snapping to 45° when `Shift` is held.
/// Returns `None` for non-finite coordinates or drags shorter than `1.0 px`.
pub(crate) fn raster_line_endpoint(start: [f64; 2], end: [f64; 2], shift: bool) -> Option<[f64; 2]> {
    if !(start.iter().all(|v| v.is_finite()) && end.iter().all(|v| v.is_finite())) {
        return None;
    }
    let (mut dx, mut dy) = (end[0] - start[0], end[1] - start[1]);
    if shift {
        let angle = (dy.atan2(dx) / std::f64::consts::FRAC_PI_4).round() * std::f64::consts::FRAC_PI_4;
        let len = dx.hypot(dy);
        dx = len * angle.cos();
        dy = len * angle.sin();
    }
    let to = [start[0] + dx, start[1] + dy];
    (dx.hypot(dy) >= 1.0 && to[0].is_finite() && to[1].is_finite()).then_some(to)
}

/// Commits a straight 2-point raster brush stroke onto the active layer (undoable & replay-captured).
pub(crate) fn finish_raster_line(app: &mut PhotocraftApp, start: [f64; 2], end: [f64; 2], mods: egui::Modifiers) {
    let Some(to) = raster_line_endpoint(start, end, mods.shift) else {
        return;
    };
    let clear = app.ui.tool_options.brush_clear && app.ui.brush_tool == Tool::Brush;
    let mut params = json!({
        "points": [[start[0], start[1], 1.0], [to[0], to[1], 1.0]],
        "erase": clear,
        "zoom": app.point_zoom(),
        "target": paint_target(app),
        "brush": {
            "smoothing": { "enabled": false, "amount": 0.0, "pulledString": false },
            "smudge": Value::Null,
        },
    });
    if clear {
        params["mode"] = json!("clear");
    }
    match app.run("paint.stroke", params) {
        Ok(_) => {
            app.ui.status_error = false;
            if !clear {
                let fg = app.session.tools.foreground;
                crate::komaphone_quick_wheel::record_recent_color(&mut app.ui.komaphone.quick_wheel, [fg[0], fg[1], fg[2]]);
            }
        }
        Err(err) => {
            app.ui.status = err;
            app.ui.status_error = true;
        }
    }
}

/// Draws a live straight-line preview for Komaphone Studio's raster Line tool.
pub(crate) fn draw_raster_line_preview(app: &PhotocraftApp, painter: &egui::Painter, xf: &ViewXform, start: [f64; 2], end: [f64; 2], mods: egui::Modifiers) {
    let Some(to) = raster_line_endpoint(start, end, mods.shift) else {
        return;
    };
    let a = xf.to_screen(start[0] as f32, start[1] as f32);
    let b = xf.to_screen(to[0] as f32, to[1] as f32);
    if !(a.is_finite() && b.is_finite()) {
        return;
    }
    let brush = &app.session.tools.brush;
    let width = (brush.size * xf.zoom).clamp(1.0, 2048.0);
    let alpha = (brush.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let [r, g, bl] = rgb_to_bytes([app.session.tools.foreground[0], app.session.tools.foreground[1], app.session.tools.foreground[2]]);
    let color = Color32::from_rgba_unmultiplied(r, g, bl, alpha);
    let clipped = if let Some(st) = app.session.active() { painter.with_clip_rect(xf.doc_rect(st.doc.bounds())) } else { painter.clone() };
    clipped.add(egui::Shape::line(vec![a, b], Stroke::new(width, color)));
    if width >= 2.0 {
        let cap_r = width * 0.5;
        clipped.circle_filled(a, cap_r, color);
        clipped.circle_filled(b, cap_r, color);
    }
    let accent = Tokens::get(painter.ctx()).accent;
    painter.extend(crate::tool_feedback::contrast_path(vec![a, b], true, accent));
}

pub(crate) fn studio_hex_rgb_readout(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let background = app.ui.color_panel.background;
    let rgb = panels::color_panel_ui::active(app);
    let mut updated: Option<[f32; 3]> = None;

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(3.0, 3.0);
        ui.label(RichText::new("#").font(theme::mono(11.0)).color(tokens.text_faint));
        let hex_id = ui.scope_id().with(("studio-color-hex", background));
        let (rect, _) = ui.allocate_exact_size(vec2(56.0, 20.0), Sense::hover());
        widgets::surface(ui, rect, tokens.field, false);
        if !tokens.bevel {
            ui.painter().rect_stroke(rect, CornerRadius::same(CHIP_RADIUS), Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
        }
        let typing = if ui.memory(|mem| mem.has_focus(hex_id)) { ui.data(|data| data.get_temp::<String>(hex_id)) } else { None };
        let [rb, gb, bb] = rgb_to_bytes(rgb);
        let mut text = typing.unwrap_or_else(|| format!("{rb:02X}{gb:02X}{bb:02X}"));
        let inner = rect.shrink2(vec2(4.0, 1.0));
        let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
        let resp = child
            .add(egui::TextEdit::singleline(&mut text).id(hex_id).char_limit(7).desired_width(inner.width()).frame(egui::Frame::NONE).font(theme::mono(11.0)))
            .accessible_name("Hex color");
        if resp.has_focus() {
            ui.data_mut(|data| data.insert_temp(hex_id, text.clone()));
        } else {
            ui.data_mut(|data| data.remove::<String>(hex_id));
        }
        if resp.changed()
            && let Some(parsed) = crate::color_picker_ui::parse_hex(&text)
        {
            updated = Some(parsed);
        }

        let [mut r, mut g, mut b] = [f32::from(rb), f32::from(gb), f32::from(bb)];
        let mut rgb_changed = false;
        for (label, name, channel) in [("R", "Red", &mut r), ("G", "Green", &mut g), ("B", "Blue", &mut b)] {
            ui.label(RichText::new(label).font(theme::mono(10.5)).color(tokens.text_faint));
            rgb_changed |= widgets::compact_value_field(ui, channel, 0.0..=255.0, "", 32.0, 20.0).accessible_name(name).changed();
        }
        if rgb_changed {
            updated = Some([r.clamp(0.0, 255.0) / 255.0, g.clamp(0.0, 255.0) / 255.0, b.clamp(0.0, 255.0) / 255.0]);
        }
    });

    if let Some(next_rgb) = updated {
        panels::color_panel_ui::set_color(app, ui.ctx(), background, next_rgb);
    }
}

/// Clears every tracked automation hit-rect owned by Studio Mode.
pub fn forget_all_studio_controls(ctx: &egui::Context) {
    forget_rects(ctx, STUDIO_ONLY_IDS.iter().chain(STUDIO_ONLY_TOOL_IDS.iter()).copied());
    komaphone_dock::forget_controls(ctx);
}

// ------------------------------------------------------------------ Shared matte primitives

fn curve_value(fraction: f32, lo: f32, hi: f32, curve: Option<f32>) -> f32 {
    let f = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { 0.0 };
    match curve {
        Some(k) if k.is_finite() && k > 0.0 => lo + f.powf(k) * (hi - lo),
        _ => lo + f * (hi - lo),
    }
}

fn curve_fraction(value: f32, lo: f32, hi: f32, curve: Option<f32>) -> f32 {
    if !value.is_finite() || hi <= lo {
        return 0.0;
    }
    let f = ((value - lo) / (hi - lo)).clamp(0.0, 1.0);
    match curve {
        Some(k) if k.is_finite() && k > 0.0 => f.powf(1.0 / k),
        _ => f,
    }
}

fn apply_slider_gestures(ui: &Ui, resp: &mut Response, value: &mut f32, spec: SliderSpec) {
    let (lo, hi) = (spec.min, spec.max);
    if !spec.enabled || hi <= lo {
        return;
    }
    if let Some(reset) = spec.reset
        && widgets::second_click(ui, resp)
    {
        let clamped = reset.clamp(lo, hi);
        if (clamped - *value).abs() > f32::EPSILON {
            *value = clamped;
            resp.mark_changed();
        }
    }
    if let Some(step) = spec.wheel_step {
        let notches = widgets::wheel_notches_of(ui, resp.id, resp.hovered(), 10.0);
        if notches != 0.0 {
            let next = (*value + notches * step).clamp(lo, hi);
            if next.is_finite() && (next - *value).abs() > f32::EPSILON {
                *value = next;
                resp.mark_changed();
            }
        }
    }
}

fn paint_horizontal_slider(ui: &mut Ui, id: Id, width: f32, value: &mut f32, spec: SliderSpec, tokens: &Tokens) -> Response {
    let sense = if spec.enabled { Sense::click_and_drag() } else { Sense::hover() };
    let (rect, _) = ui.allocate_exact_size(vec2(width.max(36.0), 18.0), Sense::hover());
    let mut resp = ui.interact(rect, id, sense);
    let track = Rect::from_center_size(rect.center(), vec2((rect.width() - 10.0).max(8.0), 5.0));
    let (lo, hi) = (spec.min, spec.max);

    if spec.enabled
        && (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
        && track.width() > 0.0
        && hi > lo
    {
        let frac = ((pos.x - track.left()) / track.width()).clamp(0.0, 1.0);
        let next = curve_value(frac, lo, hi, spec.curve);
        if (next - *value).abs() > f32::EPSILON {
            *value = next;
            resp.mark_changed();
        }
    }
    apply_slider_gestures(ui, &mut resp, value, spec);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let frac = curve_fraction(*value, lo, hi, spec.curve);
        let knob_x = track.left() + frac * track.width();
        p.rect(track, CornerRadius::same(2), tokens.field, Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
        let filled = Rect::from_min_max(track.min, pos2(knob_x, track.bottom()));
        let accent = if spec.enabled { tokens.accent } else { tokens.text_faint };
        if filled.width() > 0.5 {
            p.rect_filled(filled, CornerRadius::same(2), accent);
        }
        let thumb = Rect::from_center_size(pos2(knob_x, rect.center().y), vec2(8.0, 14.0));
        let thumb_fill = slider_thumb_fill(&resp, spec.enabled, tokens);
        p.rect(thumb, CornerRadius::same(2), thumb_fill, Stroke::new(1.0, tokens.chrome), StrokeKind::Outside);
    }

    resp.widget_info(|| egui::WidgetInfo::slider(spec.enabled, f64::from(*value), spec.label));
    resp
}

fn slider_thumb_fill(resp: &Response, enabled: bool, tokens: &Tokens) -> Color32 {
    if !enabled {
        tokens.field_border
    } else if resp.dragged() || resp.hovered() {
        tokens.text
    } else {
        tokens.text.gamma_multiply(0.92)
    }
}

pub(crate) fn paint_segment(ui: &Ui, rect: Rect, resp: &Response, label: &str, state: ButtonState, tokens: &Tokens) {
    let ButtonState { selected, enabled } = state;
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
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.5), text_color);
}

fn icon_button_colors(resp: &Response, selected: bool, enabled: bool, tokens: &Tokens) -> (Color32, Stroke, Color32) {
    if !enabled {
        (Color32::TRANSPARENT, Stroke::NONE, tokens.text_faint)
    } else if selected {
        (tokens.primary_bg, Stroke::new(1.0, tokens.accent_border), tokens.primary_text)
    } else if resp.is_pointer_button_down_on() {
        (tokens.pressed, Stroke::new(1.0, tokens.field_border), tokens.text)
    } else if resp.hovered() {
        (tokens.hover, Stroke::new(1.0, tokens.field_border), tokens.text)
    } else {
        (Color32::TRANSPARENT, Stroke::NONE, tokens.icon)
    }
}

pub(crate) fn paint_icon_button(ui: &mut Ui, size: Vec2, icon_name: &str, icon_size: f32, state: ButtonState, tokens: &Tokens) -> Response {
    let ButtonState { selected, enabled } = state;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let (fill, stroke, tint) = icon_button_colors(&resp, selected, enabled, tokens);
        if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
            ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, stroke, StrokeKind::Inside);
        }
        if resp.has_focus() && enabled {
            ui.painter().rect_stroke(rect, CornerRadius::same(CONTROL_RADIUS), Stroke::new(1.0, tokens.accent), StrokeKind::Outside);
        }
        icons::paint(ui, rect, icon_name, icon_size, tint);
    }
    resp
}

fn paint_pill_button(ui: &mut Ui, label: &str, selected: bool, enabled: bool, tokens: &Tokens) -> Response {
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, tokens.text);
    let size = vec2(galley.size().x + 16.0, CONTROL_HEIGHT);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if ui.is_rect_visible(rect) {
        let (fill, border, text_color) = if !enabled {
            (tokens.field, tokens.card_border, tokens.text_faint)
        } else if selected {
            (tokens.primary_bg, tokens.accent_border, tokens.primary_text)
        } else if resp.is_pointer_button_down_on() {
            (tokens.pressed, tokens.field_border, tokens.text)
        } else if resp.hovered() {
            (tokens.hover, tokens.field_border, tokens.text)
        } else {
            (tokens.field, tokens.field_border, tokens.text)
        };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().galley_with_override_text_color(rect.center() - galley.size() * 0.5, galley, text_color);
    }
    resp
}

fn paint_dropdown_pill(ui: &mut Ui, label: &str, max_width: f32, active: bool, tokens: &Tokens) -> Response {
    let pad_x = 8.0;
    let chevron_w = 12.0;
    let text_max = (max_width - pad_x * 2.0 - chevron_w).max(20.0);
    let galley = crate::tab_strip::elided(ui, label, FontId::proportional(11.5), tokens.text, text_max);
    let width = (pad_x * 2.0 + galley.size().x + chevron_w).min(max_width);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), Sense::click());
    if ui.is_rect_visible(rect) {
        let fill = if resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if resp.hovered() {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if active || resp.has_focus() { tokens.accent_border } else { tokens.field_border };
        ui.painter().rect(rect, CornerRadius::same(CONTROL_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        let text_pos = pos2(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5);
        ui.painter().galley(text_pos, galley, tokens.text);
        let chevron_rect = Rect::from_min_size(pos2(rect.right() - pad_x - 8.0, rect.top()), vec2(8.0, rect.height()));
        widgets::chevron_icon(ui, chevron_rect, ui.style().interact(&resp), false);
    }
    resp
}

pub(crate) fn attach_tooltip(resp: Response, tip: &str, enabled: bool) -> Response {
    let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    resp.on_hover_text(tip).on_disabled_hover_text(tip)
}

fn paint_vertical_panel_edge(ui: &Ui, margin: Margin, right_edge: bool, color: Color32) {
    let inner = ui.max_rect();
    let outer = Rect::from_min_max(
        pos2(inner.left() - f32::from(margin.left), inner.top() - f32::from(margin.top)),
        pos2(inner.right() + f32::from(margin.right), inner.bottom() + f32::from(margin.bottom)),
    );
    let x = if right_edge { outer.right() - 0.5 } else { outer.left() + 0.5 };
    ui.painter().with_clip_rect(outer.intersect(ui.ctx().content_rect())).vline(x, outer.y_range(), Stroke::new(1.0, color));
}

fn paint_bottom_panel_edge(ui: &Ui, margin: Margin, color: Color32) {
    let inner = ui.max_rect();
    let outer = Rect::from_min_max(
        pos2(inner.left() - f32::from(margin.left), inner.top() - f32::from(margin.top)),
        pos2(inner.right() + f32::from(margin.right), inner.bottom() + f32::from(margin.bottom)),
    );
    ui.painter().with_clip_rect(outer.intersect(ui.ctx().content_rect())).hline(outer.x_range(), outer.bottom() - 0.5, Stroke::new(1.0, color));
}

pub(crate) fn rgb_to_bytes(rgb: [f32; 3]) -> [u8; 3] {
    rgb.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5).clamp(0.0, 255.0) as u8)
}

fn rgba_to_color32(c: [f32; 4]) -> Color32 {
    let [r, g, b] = rgb_to_bytes([c[0], c[1], c[2]]);
    Color32::from_rgb(r, g, b)
}

fn invoke_status(app: &mut PhotocraftApp, ctx: &egui::Context, id: &str, params: Value) {
    if let Err(error) = menus::invoke(app, ctx, id, params) {
        app.ui.status = error;
        app.ui.status_error = true;
    }
}

#[cfg(test)]
mod tests {
    use egui::{Pos2, Rect, vec2};
    use photocraft_engine::Session;
    use serde_json::json;

    use crate::panels;
    use crate::{PhotocraftApp, Services};

    use super::{
        STUDIO_OPTIONS_HEIGHT, brush_settings_label, curve_fraction, curve_value, finish_raster_line, is_raster_line_tool, raster_line_endpoint,
        studio_options_bar, studio_sidebar, studio_tools_rail_min_height,
    };

    #[test]
    fn studio_tools_rail_fits_720p_height_budget_without_scrolling() {
        let total = studio_tools_rail_min_height();
        let available_720p = 720.0 - 44.0 - STUDIO_OPTIONS_HEIGHT - 46.0;
        assert!(total <= 570.0, "studio rail height {total} exceeds 570 px budget");
        assert!(total <= available_720p, "studio rail height {total} exceeds {available_720p} px at 1280x720");

        for value in [1.0_f32, 20.0, 100.0, 500.0] {
            let f = curve_fraction(value, 1.0, 500.0, Some(3.0));
            let back = curve_value(f, 1.0, 500.0, Some(3.0));
            assert!((back - value).abs() < 1e-2, "curve round-trip failed for {value}: {back}");
        }
        assert_eq!(curve_fraction(f32::NAN, 1.0, 500.0, Some(3.0)), 0.0);
        assert_eq!(curve_fraction(800.0, 1.0, 500.0, Some(3.0)), 1.0);
    }

    #[test]
    fn brush_settings_label_shows_full_hint_at_720p_and_compacts_gracefully() {
        assert_eq!(brush_settings_label(1260.0), "Brush Settings (F5)");
        assert_eq!(brush_settings_label(960.0), "Brush Settings (F5)");
        assert_eq!(brush_settings_label(900.0), "Brush Settings");
        assert_eq!(brush_settings_label(760.0), "Settings");
    }

    #[test]
    fn sidebar_writes_f32_color_field_fill_and_options_bar_sanitizes_blender() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.tool = crate::Tool::Brush;
        app.run("file.new", json!({"width": 256, "height": 256})).unwrap();
        app.run("tools.setBrush", json!({"preset": "Blender Basic"})).unwrap();
        assert!(app.session.tools.brush.smudge.is_some());

        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, app.ui.theme);
        ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
            studio_options_bar(&mut app, ui);
            studio_sidebar(&mut app, ui);
        })
        .textures_delta
        .clear();
        assert!(app.session.tools.brush.smudge.is_none(), "Studio options bar must map active Blender back to standard Brush");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "brush.blenders").is_none());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "studio.blender.basic").is_none());
        let id = panels::color_field_fill_id();
        assert!(ctx.data(|d| d.get_temp::<f32>(id)).is_some(), "expected f32 color_field_fill_id");
        assert!(ctx.data(|d| d.get_temp::<f64>(id)).is_none(), "unexpected f64 color_field_fill_id");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "studio.brush.mode").is_some());
    }

    #[test]
    fn raster_line_draws_on_active_layer_with_snap_and_guards_locked_or_shape_layers() {
        assert_eq!(raster_line_endpoint([10.0, 10.0], [10.2, 10.2], false), None);
        assert_eq!(raster_line_endpoint([f64::NAN, 0.0], [50.0, 50.0], false), None);
        let snapped = raster_line_endpoint([0.0, 0.0], [100.0, 5.0], true).expect("snapped");
        assert!(snapped[1].abs() < 1e-6, "Shift must snap near-horizontal line to 0°: {snapped:?}");

        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.run("file.new", json!({"width": 128, "height": 128, "background": "white"})).unwrap();
        app.run("tools.setColors", json!({"foreground": "#cc2211"})).unwrap();
        app.run("tools.setBrush", json!({"brush": {"size": 6.0, "hardness": 1.0, "opacity": 1.0}})).unwrap();
        assert!(is_raster_line_tool(&app, crate::Tool::Line));

        let layers_before = app.session.active().unwrap().doc.layers.len();
        finish_raster_line(&mut app, [16.0, 64.0], [112.0, 64.0], egui::Modifiers::NONE);
        assert!(!app.ui.status_error, "unexpected error: {}", app.ui.status);
        assert_eq!(app.session.active().unwrap().doc.layers.len(), layers_before, "raster line must not create a new layer");
        assert!(!app.ui.komaphone.quick_wheel.recent_colors.is_empty(), "raster line should record recent color");
        let mid = photocraft_compose::render(&app.session.active().unwrap().doc, photocraft_geom::Rect::new(64, 64, 65, 65)).px[0];
        assert!(mid[0] > 0.6 && mid[1] < 0.3, "expected red line pixel at midpoint, got {mid:?}");

        // Undo reverts the raster line cleanly.
        app.run("edit.undo", json!({})).unwrap();
        let after_undo = photocraft_compose::render(&app.session.active().unwrap().doc, photocraft_geom::Rect::new(64, 64, 65, 65)).px[0];
        assert!(after_undo[0] > 0.95 && after_undo[1] > 0.95, "undo must restore pixel: {after_undo:?}");

        // Locked layer produces an error without adding a layer.
        app.run("layer.new.layer", json!({"name": "Locked"})).unwrap();
        let locked_id = app.session.active().unwrap().active_layer.unwrap().0;
        app.run("layer.setProps", json!({"layer": locked_id, "locks": {"pixels": true}})).unwrap();
        let count_locked = app.session.active().unwrap().doc.layers.len();
        finish_raster_line(&mut app, [10.0, 10.0], [90.0, 90.0], egui::Modifiers::NONE);
        assert!(app.ui.status_error, "locked layer must report an error");
        assert_eq!(app.session.active().unwrap().doc.layers.len(), count_locked);

        // Vector shape layer in Komaphone reports an error instead of creating another layer.
        app.run("shape.create", json!({"kind": "rect", "rect": [4, 4, 20, 20], "fill": "#000000"})).unwrap();
        let count_shape = app.session.active().unwrap().doc.layers.len();
        app.ui.status_error = false;
        finish_raster_line(&mut app, [10.0, 10.0], [90.0, 90.0], egui::Modifiers::NONE);
        assert!(app.ui.status_error, "non-raster shape layer must report an error");
        assert_eq!(app.session.active().unwrap().doc.layers.len(), count_shape);

        // Advanced workspace retains vector Tool::Line.
        app.ui.komaphone.enabled = false;
        assert!(!is_raster_line_tool(&app, crate::Tool::Line));
    }
}
