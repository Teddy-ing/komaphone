//! Simple Mode vs. Studio Mode adaptive drawing chrome for Komaphone.
//!
//! Styled in Krita 5's authentic matte neutral desktop grammar via [`theme::Tokens`]: flat
//! neutral surfaces, crisp 1 px dividers and borders, modest 3-4 px corners, restrained accent
//! highlights, and calm emerald strictly via [`crate::komaphone_account::semantic_emerald`].
//! All drawing, brush, color, and layer mutations cross the existing engine command seam.

use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Layout, Margin, Popup, PopupCloseBehavior, Rect, Response, RichText, Sense, Stroke,
    StrokeKind, Ui, UiBuilder, Vec2, pos2, vec2,
};
use photocraft_color::BlendMode;
use photocraft_doc::{Layer, LayerId};
use photocraft_engine::party::Mode;
use photocraft_engine::party::room::RoomView;
use photocraft_paint::{BrushPreset, BrushSettings, MAX_BRUSH_SIZE, SmudgeSettings, TipShape};
use serde_json::{Value, json};

use crate::komaphone_account::semantic_emerald;
use crate::komaphone_workspace::{TOOLS, editing_in_progress, forget_rect, forget_rects, layers, local_save_label, remember};
use crate::state::ColorPanelMode;
use crate::theme::{self, Tokens};
use crate::{PhotocraftApp, Tool, icons, menus, panels, widgets};

const CONTROL_RADIUS: u8 = 4;
const CHIP_RADIUS: u8 = 3;
const CONTROL_HEIGHT: f32 = 24.0;

const MODE_TOGGLE_WIDTH: f32 = 108.0;
const MODE_TOGGLE_HEIGHT: f32 = 24.0;
const MODE_DISABLED_TIP: &str = "Finish your active stroke before switching modes";

const SIMPLE_RAIL_WIDTH: f32 = 84.0;
const SIMPLE_OPTIONS_HEIGHT: f32 = 36.0;
const SIMPLE_SIDEBAR_WIDTH: f32 = 268.0;
const SIMPLE_TOOL_SIZE: f32 = 34.0;
const SIMPLE_TOOL_GAP: f32 = 4.0;
const SIMPLE_TOOL_ICON: f32 = 18.0;

const STUDIO_RAIL_WIDTH: f32 = 50.0;
const STUDIO_OPTIONS_HEIGHT: f32 = 38.0;
const STUDIO_SIDEBAR_WIDTH: f32 = 284.0;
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
const DEFAULT_FILL_TOLERANCE: f32 = 32.0;

/// Six streamlined drawing tools displayed in Simple Mode's 2x3 left rail.
pub const SIMPLE_TOOLS: &[(Tool, &str)] = &[
    (Tool::Brush, "Brush"),
    (Tool::Pencil, "Pencil"),
    (Tool::Eraser, "Eraser"),
    (Tool::PaintBucket, "Fill"),
    (Tool::Eyedropper, "Pick color"),
    (Tool::Hand, "Pan"),
];

const MODE_TOGGLE_IDS: &[&str] = &["komaphone.mode.toggle", "komaphone.mode.simple", "komaphone.mode.studio"];

const SIMPLE_BRUSH_IDS: &[&str] = &[
    "simple.brush.ink",
    "simple.brush.marker",
    "simple.brush.pencil",
    "simple.brush.soft",
    "simple.brush.airbrush",
    "simple.brush.blender",
    "simple.brush.eraser",
];

const SIMPLE_FILL_IDS: &[&str] = &["simple.fill.tolerance", "simple.fill.contiguous"];

const SIMPLE_ONLY_IDS: &[&str] = &[
    "simple.slider.size",
    "simple.slider.opacity",
    "simple.brush.ink",
    "simple.brush.marker",
    "simple.brush.pencil",
    "simple.brush.soft",
    "simple.brush.airbrush",
    "simple.brush.blender",
    "simple.brush.eraser",
    "simple.fill.tolerance",
    "simple.fill.contiguous",
    "simple.layer.add",
    "simple.layer.up",
    "simple.layer.down",
    "simple.layer.delete",
    "simple.layer.opacity",
];

const STUDIO_BLENDER_IDS: &[&str] =
    &["studio.blender.blur", "studio.blender.basic", "studio.blender.knifeEdge", "studio.blender.texturedSoft", "studio.blender.rake", "studio.blender.tune"];

const STUDIO_ONLY_IDS: &[&str] = &[
    "studio.color.fg",
    "studio.color.bg",
    "studio.color.swap",
    "studio.brush.size",
    "studio.brush.opacity",
    "studio.brush.hardness",
    "studio.brush.smoothing",
    "studio.blender.blur",
    "studio.blender.basic",
    "studio.blender.knifeEdge",
    "studio.blender.texturedSoft",
    "studio.blender.rake",
    "studio.blender.tune",
    "studio.sidebar.color",
    "studio.sidebar.swatches",
    "studio.sidebar.colorMode",
    "brush.settings",
    "brush.blenders",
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
struct QuickBrush {
    label: &'static str,
    slug: &'static str,
    tool: Tool,
    candidates: &'static [&'static str],
    tooltip: &'static str,
}

const QUICK_BRUSHES: &[QuickBrush] = &[
    QuickBrush { label: "Ink", slug: "ink", tool: Tool::Brush, candidates: &["Ink Pen", "Hard Round Fine"], tooltip: "Crisp opaque ink pen" },
    QuickBrush { label: "Marker", slug: "marker", tool: Tool::Brush, candidates: &["Marker", "Hard Round"], tooltip: "Smooth bold marker brush" },
    QuickBrush { label: "Pencil", slug: "pencil", tool: Tool::Pencil, candidates: &["Soft Pencil", "Hard Pencil"], tooltip: "Sketching pencil" },
    QuickBrush { label: "Soft", slug: "soft", tool: Tool::Brush, candidates: &["Soft Round"], tooltip: "Soft feathered round brush" },
    QuickBrush {
        label: "Airbrush",
        slug: "airbrush",
        tool: Tool::Brush,
        candidates: &["Airbrush Soft", "Airbrush Pressure Flow"],
        tooltip: "Gentle layered airbrush",
    },
    QuickBrush { label: "Blender", slug: "blender", tool: Tool::Brush, candidates: &["Blender Basic", "Blender Blur"], tooltip: "Soft color smudge blender" },
    QuickBrush { label: "Eraser", slug: "eraser", tool: Tool::Eraser, candidates: &[], tooltip: "Switch to the Eraser tool" },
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
struct ButtonState {
    selected: bool,
    enabled: bool,
}

/// Returns whether the user can safely switch between Simple Mode and Studio Mode right now.
pub fn can_switch_mode(app: &PhotocraftApp) -> bool {
    !editing_in_progress(app)
        && !app.ui.world.unfinished()
        && !app.ui.canvas.has_uncommitted_drawing()
        && app.brush_resize.is_none()
        && app.ui.world.brush_resize.is_none()
}

/// Switches between Simple Mode (`false`) and Studio Mode (`true`) without altering brush
/// parameters, layers, masks, or blend modes. Refuses cleanly while an edit is in flight.
pub fn set_studio_mode(app: &mut PhotocraftApp, studio: bool) {
    if !can_switch_mode(app) || app.ui.komaphone.studio_mode == studio {
        return;
    }
    app.ui.komaphone.studio_mode = studio;
    if !studio && !SIMPLE_TOOLS.iter().any(|(tool, _)| *tool == app.ui.tool) {
        crate::tool_memory::select(app, Tool::Brush);
    }
}

/// Compact matte segmented `[ Simple | Studio ]` toggle suitable for the Solo header,
/// 44 px Party Banner, and Shared Canvas header (including right-to-left layouts).
pub fn mode_toggle(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let enabled = can_switch_mode(app);
    let studio = app.ui.komaphone.studio_mode;
    let (outer, outer_resp) = ui.allocate_exact_size(vec2(MODE_TOGGLE_WIDTH, MODE_TOGGLE_HEIGHT), Sense::hover());
    let inner = outer.shrink(2.0);
    let mid_x = inner.center().x;
    let simple_rect = Rect::from_min_max(inner.min, pos2(mid_x - 0.5, inner.max.y));
    let studio_rect = Rect::from_min_max(pos2(mid_x + 0.5, inner.min.y), inner.max);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let simple_resp = ui.interact(simple_rect, outer_resp.id.with("simple"), sense);
    let studio_resp = ui.interact(studio_rect, outer_resp.id.with("studio"), sense);

    if ui.is_rect_visible(outer) {
        ui.painter().rect(outer, CornerRadius::same(CONTROL_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
        paint_segment(ui, simple_rect, &simple_resp, "Simple", ButtonState { selected: !studio, enabled }, &tokens);
        paint_segment(ui, studio_rect, &studio_resp, "Studio", ButtonState { selected: studio, enabled }, &tokens);
    }

    simple_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, !studio, "Simple Mode"));
    studio_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, enabled, studio, "Studio Mode"));
    let simple_tip = if enabled { "Switch to Simple Mode (streamlined tools and sliders)" } else { MODE_DISABLED_TIP };
    let studio_tip = if enabled { "Switch to Studio Mode (full tool rail and brush controls)" } else { MODE_DISABLED_TIP };
    let simple_resp = attach_tooltip(simple_resp, simple_tip, enabled);
    let studio_resp = attach_tooltip(studio_resp, studio_tip, enabled);

    remember(ui, "komaphone.mode.toggle", &outer_resp);
    remember(ui, "komaphone.mode.simple", &simple_resp);
    remember(ui, "komaphone.mode.studio", &studio_resp);

    if enabled && simple_resp.clicked() {
        set_studio_mode(app, false);
    } else if enabled && studio_resp.clicked() {
        set_studio_mode(app, true);
    }
}

/// Simple Mode's 84 px left rail: 6 SVG tool icons in a 2x3 grid above dual vertical
/// Size and Opacity sliders with live numeric readouts.
pub fn simple_tools_rail(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(6, 8);
    egui::Panel::left("komaphone-tools").exact_size(SIMPLE_RAIL_WIDTH).resizable(false).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin)).show(
        ui,
        |ui| {
            paint_vertical_panel_edge(ui, margin, true, tokens.separator);
            ui.spacing_mut().item_spacing = vec2(SIMPLE_TOOL_GAP, SIMPLE_TOOL_GAP);
            for row in SIMPLE_TOOLS.chunks(2) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SIMPLE_TOOL_GAP;
                    for &(tool, label) in row {
                        let selected = app.ui.tool == tool;
                        let resp = paint_icon_button(
                            ui,
                            vec2(SIMPLE_TOOL_SIZE, SIMPLE_TOOL_SIZE),
                            icons::tool_icon(tool),
                            SIMPLE_TOOL_ICON,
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
                });
            }

            ui.add_space(6.0);
            widgets::hairline(ui);
            ui.add_space(6.0);

            crate::paint_mouse::sync_tool_brush(app);
            let before = app.session.tools.brush.clone();
            let mut brush = before.clone();
            let brush_like = is_brush_tool(app.ui.tool);
            simple_vertical_sliders(ui, &mut brush, brush_like, &tokens);
            crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
        },
    );
}

fn simple_vertical_sliders(ui: &mut Ui, brush: &mut BrushSettings, enabled: bool, tokens: &Tokens) {
    let header_h = 28.0;
    let track_h = (ui.available_height() - header_h - 6.0).clamp(72.0, 380.0);
    let col_w = SIMPLE_TOOL_SIZE;
    let total_w = col_w * 2.0 + SIMPLE_TOOL_GAP;
    let (row_rect, _) = ui.allocate_exact_size(vec2(total_w, header_h + track_h + 2.0), Sense::hover());

    let size_text = format_compact_px(brush.size);
    let opac_text = format!("{:.0}%", brush.opacity.clamp(0.0, 1.0) * 100.0);

    let left_rect = Rect::from_min_size(row_rect.min, vec2(col_w, row_rect.height()));
    let right_rect = Rect::from_min_size(pos2(row_rect.left() + col_w + SIMPLE_TOOL_GAP, row_rect.top()), vec2(col_w, row_rect.height()));

    let size_spec = SliderSpec {
        label: "Brush size",
        min: 1.0,
        max: SLIDER_MAX_BRUSH_SIZE,
        curve: Some(3.0),
        reset: Some(DEFAULT_BRUSH_SIZE),
        wheel_step: Some(1.0),
        enabled,
    };
    let size_resp = paint_vertical_slider_column(ui, left_rect, ("Size", &size_text), &mut brush.size, size_spec, tokens);
    let size_tip = if enabled {
        format!("Brush size: {:.0} px (drag, scroll, double-click to reset)", brush.size.max(0.0))
    } else {
        "Switch to Brush, Pencil, or Eraser to adjust size".into()
    };
    let size_resp = attach_tooltip(size_resp, &size_tip, enabled);
    remember(ui, "simple.slider.size", &size_resp);

    let opac_spec = SliderSpec { label: "Brush opacity", min: 0.0, max: 1.0, curve: None, reset: Some(1.0), wheel_step: Some(0.02), enabled };
    let opac_resp = paint_vertical_slider_column(ui, right_rect, ("Opac", &opac_text), &mut brush.opacity, opac_spec, tokens);
    let opac_tip = if enabled {
        format!("Brush opacity: {:.0}% (drag, scroll, double-click to reset)", brush.opacity.clamp(0.0, 1.0) * 100.0)
    } else {
        "Switch to Brush, Pencil, or Eraser to adjust opacity".into()
    };
    let opac_resp = attach_tooltip(opac_resp, &opac_tip, enabled);
    remember(ui, "simple.slider.opacity", &opac_resp);
}

/// Simple Mode's 36 px single-row options bar: 7 quick-brush pills + `All brushes` when a
/// brush-like tool is active, or concise friendly options for Fill, Pick color, and Pan.
pub fn simple_options_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(10, 0);
    egui::Panel::top("komaphone-brush-options").exact_size(SIMPLE_OPTIONS_HEIGHT).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin)).show(
        ui,
        |ui| {
            paint_bottom_panel_edge(ui, margin, tokens.separator);
            egui::ScrollArea::horizontal().id_salt("komaphone-simple-options-scroll").auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if is_brush_tool(app.ui.tool) && app.ui.transform.is_none() {
                        simple_brush_options_row(app, ui, &tokens);
                    } else if app.ui.tool == Tool::PaintBucket && app.ui.transform.is_none() {
                        simple_fill_options_row(app, ui, &tokens);
                    } else if app.ui.tool == Tool::Eyedropper && app.ui.transform.is_none() {
                        forget_simple_tool_options(ui.ctx(), true, true, true);
                        forget_rect(ui.ctx(), "brush.presets");
                        ui.label(RichText::new("Click canvas to sample color").size(12.0).color(tokens.text_dim));
                    } else if app.ui.tool == Tool::Hand && app.ui.transform.is_none() {
                        forget_simple_tool_options(ui.ctx(), true, true, false);
                        forget_rect(ui.ctx(), "brush.presets");
                        ui.label(RichText::new("Drag or hold Space to move canvas").size(12.0).color(tokens.text_dim));
                        widgets::vline(ui, 18.0);
                        let enabled = menus::is_enabled(app, "view.fitOnScreen");
                        let fit_resp = paint_pill_button(ui, "Fit view", false, enabled, &tokens);
                        fit_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Fit view"));
                        let fit_resp = attach_tooltip(fit_resp, "Fit drawing on screen", enabled);
                        remember(ui, "view.fitOnScreen", &fit_resp);
                        if enabled && fit_resp.clicked() {
                            invoke_status(app, ui.ctx(), "view.fitOnScreen", json!({}));
                        }
                    } else {
                        forget_simple_tool_options(ui.ctx(), true, true, true);
                        forget_rect(ui.ctx(), "brush.presets");
                        ui.label(RichText::new("Transform active - press Enter to apply or Esc to cancel").size(12.0).color(tokens.text_dim));
                    }
                });
            });
        },
    );
}

fn simple_brush_options_row(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    forget_rects(ui.ctx(), SIMPLE_FILL_IDS.iter().copied());
    forget_rect(ui.ctx(), "view.fitOnScreen");
    crate::paint_mouse::sync_tool_brush(app);
    let active_slug = active_quick_brush(app);
    let mut picked: Option<QuickBrush> = None;
    for &qb in QUICK_BRUSHES {
        let selected = active_slug == Some(qb.slug);
        let resp = paint_pill_button(ui, qb.label, selected, true, tokens);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, qb.label));
        let resp = attach_tooltip(resp, qb.tooltip, true);
        remember(ui, &format!("simple.brush.{}", qb.slug), &resp);
        if resp.clicked() {
            picked = Some(qb);
        }
    }
    widgets::vline(ui, 18.0);
    let all_resp = paint_pill_button(ui, "All brushes", false, true, tokens);
    all_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "All brushes"));
    let all_resp = attach_tooltip(all_resp, "Browse all brush presets", true);
    remember(ui, "brush.presets", &all_resp);
    if all_resp.clicked() {
        crate::brush_picker::open(&mut app.ui, ui.ctx(), [all_resp.rect.left(), all_resp.rect.bottom()]);
    }
    if let Some(qb) = picked {
        apply_quick_brush(app, qb);
    }
}

fn simple_fill_options_row(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    forget_rects(ui.ctx(), SIMPLE_BRUSH_IDS.iter().copied());
    forget_rect(ui.ctx(), "brush.presets");
    forget_rect(ui.ctx(), "view.fitOnScreen");
    ui.label(RichText::new("Tolerance").size(12.0).color(tokens.text_dim));
    let spec =
        SliderSpec { label: "Fill tolerance", min: 0.0, max: 255.0, curve: None, reset: Some(DEFAULT_FILL_TOLERANCE), wheel_step: Some(1.0), enabled: true };
    let tol_resp = paint_horizontal_slider(ui, ui.scope_id().with("simple-fill-tol"), 116.0, &mut app.ui.tool_options.tolerance, spec, tokens);
    let tol_resp = attach_tooltip(tol_resp, "Color similarity threshold (0-255)", true);
    remember(ui, "simple.fill.tolerance", &tol_resp);
    ui.label(RichText::new(format!("{:.0}", app.ui.tool_options.tolerance.clamp(0.0, 255.0))).font(theme::mono(11.5)).color(tokens.text));
    widgets::vline(ui, 18.0);
    let contig_resp = widgets::checkbox(ui, &mut app.ui.tool_options.contiguous, "Contiguous");
    remember(ui, "simple.fill.contiguous", &contig_resp);
}

fn forget_simple_tool_options(ctx: &egui::Context, brushes: bool, fill: bool, fit: bool) {
    if brushes {
        forget_rects(ctx, SIMPLE_BRUSH_IDS.iter().copied());
    }
    if fill {
        forget_rects(ctx, SIMPLE_FILL_IDS.iter().copied());
    }
    if fit {
        forget_rect(ctx, "view.fitOnScreen");
    }
}

/// Simple Mode's 268 px right panel: optional Party Round card, native Hue Ring + SV Triangle
/// Color Wheel, bounded Swatches panel, and a slim Layers list preserving Studio `"FX"` badges.
pub fn simple_sidebar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::same(8);
    let in_party = crate::komaphone_game_view::is_active_party_drawing(app);
    egui::Panel::right("komaphone-sidebar")
        .exact_size(SIMPLE_SIDEBAR_WIDTH)
        .resizable(false)
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin))
        .show(ui, |ui| {
            paint_vertical_panel_edge(ui, margin, false, tokens.separator);
            ui.spacing_mut().item_spacing.y = 4.0;
            if in_party {
                simple_party_round_card(app, ui, &tokens);
                ui.add_space(2.0);
            }

            let (wheel_fill, swatch_h) = simple_sidebar_heights(ui.available_height(), in_party);
            ui.label(RichText::new("Color").strong().size(12.0).color(tokens.text));
            ui.data_mut(|data| data.insert_temp::<f32>(panels::color_field_fill_id(), wheel_fill));
            panels::color_panel_ui::wheel(app, ui);
            crate::apply_color::track_focus(ui.ctx());

            ui.add_space(4.0);
            widgets::hairline(ui);
            ui.add_space(2.0);
            ui.label(RichText::new("Swatches").strong().size(12.0).color(tokens.text));
            bounded_swatches_panel(app, ui, swatch_h);

            ui.add_space(6.0);
            widgets::hairline(ui);
            ui.add_space(2.0);
            simple_layers(app, ui, &tokens);
        });
}

fn simple_sidebar_heights(available: f32, in_party: bool) -> (f32, f32) {
    let max_wheel: f32 = if in_party { 246.0 } else { 268.0 };
    let max_swatch: f32 = if in_party { 112.0 } else { 122.0 };
    // Reserve ~80 px for headings + divider gaps and 130 px for slim Layers (>=3 visible rows).
    let avail = if available.is_finite() { available } else { max_wheel + max_swatch + 210.0 };
    let budget = (avail - 80.0 - 130.0).max(168.0);
    if budget >= max_wheel + max_swatch {
        return (max_wheel, max_swatch);
    }
    let swatch_h = (budget * 0.30).clamp(76.0, max_swatch);
    let wheel_fill = (budget - swatch_h).clamp(160.0, max_wheel);
    (wheel_fill, swatch_h)
}

fn simple_party_round_card(app: &PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let Some(room) = app.session.rooms.status.room.as_ref() else { return };
    let title = party_round_title(room);
    let submitted = room.assignment.as_ref().is_some_and(|assignment| assignment.submitted);
    let save_label = local_save_label(app);
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(CONTROL_RADIUS))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0));
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.add(egui::Label::new(RichText::new(&title).strong().size(11.5).color(tokens.text)).selectable(false).truncate());
            if room.mode == Mode::ExquisiteCorpse {
                let emerald = semantic_emerald(tokens);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    for (idx, part) in [(0u8, "Head"), (1u8, "Torso"), (2u8, "Legs")] {
                        let done = idx < room.round || (idx == room.round && submitted);
                        let current = idx == room.round && !submitted;
                        let (dot_rect, _) = ui.allocate_exact_size(vec2(9.0, 12.0), Sense::hover());
                        if done {
                            ui.painter().circle_filled(dot_rect.center(), 3.5, emerald);
                        } else if current {
                            ui.painter().circle_filled(dot_rect.center(), 3.5, tokens.accent);
                        } else {
                            ui.painter().circle_stroke(dot_rect.center(), 3.0, Stroke::new(1.1, tokens.field_border));
                        }
                        let color = if current { tokens.text } else { tokens.text_dim };
                        ui.label(RichText::new(part).size(10.5).color(color));
                    }
                });
            }
            ui.add(egui::Label::new(RichText::new(&save_label).size(10.5).color(tokens.text_dim)).selectable(false).truncate());
        });
}

fn party_round_title(room: &RoomView) -> String {
    let current = u16::from(room.round) + 1;
    match room.mode {
        Mode::ExquisiteCorpse => {
            let part = match room.round {
                0 => "Head",
                1 => "Torso",
                2 => "Legs",
                _ => "Part",
            };
            format!("Exquisite Corpse · Rd {current}: {part}")
        }
        Mode::Animation { rotations } => {
            let total = room
                .mode
                .rounds(room.members.len())
                .map(u16::from)
                .unwrap_or_else(|_| u16::from(rotations).saturating_mul(u16::try_from(room.members.len().max(1)).unwrap_or(1)));
            format!("Animation · Rd {current}/{total}")
        }
    }
}

fn bounded_swatches_panel(app: &mut PhotocraftApp, ui: &mut Ui, height: f32) {
    let width = ui.available_width().max(40.0);
    let (slot, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let mut child = ui.new_child(UiBuilder::new().max_rect(slot).layout(Layout::top_down(Align::Min)));
    child.set_clip_rect(child.clip_rect().intersect(slot));
    panels::swatches_ui::panel(app, &mut child);
}

fn simple_layers(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let room_refusal = app.session.room_active_edit_refusal();
    let editable = room_refusal.is_none();
    let doc_info = app.session.active().map(|st| (st.doc.clone(), st.active_layer));
    let mut actions: Vec<(&'static str, Value)> = Vec::new();

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.label(RichText::new(tl!("Layers")).strong().size(12.0).color(tokens.text));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let menu_btn = widgets::panel_menu_button(ui);
            remember(ui, "layers.menu", &menu_btn);
            Popup::menu(&menu_btn).show(|ui| {
                widgets::style_spectrum_popup_menu(ui);
                ui.set_min_width(190.0);
                panels::layer_row_ui::panel_menu(app, ui);
            });
            simple_layer_action_buttons(app, ui, doc_info.as_ref().map(|(d, a)| (d.as_ref(), *a)), editable, tokens, &mut actions);
        });
    });

    if let Some(reason) = room_refusal.as_deref() {
        egui::Frame::NONE.fill(tokens.field).corner_radius(CornerRadius::same(CHIP_RADIUS)).inner_margin(Margin::symmetric(6, 4)).show(ui, |ui| {
            ui.label(RichText::new(reason).size(10.5).color(tokens.text_dim));
        });
    }

    let Some((doc, active)) = doc_info else {
        forget_rect(ui.ctx(), "simple.layer.opacity");
        ui.label(RichText::new("Create or reopen a drawing to begin.").size(11.5).color(tokens.text_dim));
        dispatch_layer_actions(app, actions);
        return;
    };

    if let Some(layer) = active.and_then(|id| doc.layer(id)) {
        simple_layer_opacity_row(ui, &doc, layer, editable, tokens, &mut actions);
    } else {
        forget_rect(ui.ctx(), "simple.layer.opacity");
    }

    let rows = crate::layer_tree_ui::display_rows(&doc, true);
    egui::ScrollArea::vertical().id_salt("komaphone-simple-layers-scroll").auto_shrink([false, false]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        for (depth, layer) in rows {
            simple_layer_row(ui, depth, layer, ButtonState { selected: active == Some(layer.id), enabled: editable }, tokens, &mut actions);
        }
    });

    dispatch_layer_actions(app, actions);
}

fn simple_layer_action_buttons(
    app: &PhotocraftApp,
    ui: &mut Ui,
    doc_info: Option<(&photocraft_doc::Document, Option<LayerId>)>,
    editable: bool,
    tokens: &Tokens,
    actions: &mut Vec<(&'static str, Value)>,
) {
    let active_id = doc_info.and_then(|(_, active)| active);
    let layer_count = doc_info.map_or(0, |(doc, _)| doc.layers.len());
    let active_is_bg = doc_info.is_some_and(|(doc, active)| active.and_then(|id| doc.layer(id)).is_some_and(|l| crate::doc_props_ui::is_background(doc, l)));

    let can_delete = editable && layer_count > 1 && active_id.is_some() && menus::is_enabled(app, "layer.delete");
    let trash = paint_icon_button(ui, vec2(20.0, 20.0), "trash", 12.0, ButtonState { selected: false, enabled: can_delete }, tokens);
    trash.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_delete, "Delete layer"));
    let trash = attach_tooltip(trash, if can_delete { "Delete layer" } else { "A document must keep at least one layer" }, can_delete);
    remember(ui, "simple.layer.delete", &trash);
    if can_delete
        && trash.clicked()
        && let Some(id) = active_id
    {
        actions.push(("layer.delete", json!({ "layer": id.0 })));
    }

    let can_down = editable && !active_is_bg && active_id.is_some() && menus::is_enabled(app, "layer.arrange.sendBackward");
    let down = paint_icon_button(ui, vec2(20.0, 20.0), "chevron-down", 12.0, ButtonState { selected: false, enabled: can_down }, tokens);
    down.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_down, "Move layer down"));
    let down = attach_tooltip(down, "Move layer down", can_down);
    remember(ui, "simple.layer.down", &down);
    if can_down
        && down.clicked()
        && let Some(id) = active_id
    {
        actions.push(("layer.arrange.sendBackward", json!({ "layer": id.0 })));
    }

    let can_up = editable && !active_is_bg && active_id.is_some() && menus::is_enabled(app, "layer.arrange.bringForward");
    let up = paint_icon_button(ui, vec2(20.0, 20.0), "chevron-up", 12.0, ButtonState { selected: false, enabled: can_up }, tokens);
    up.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_up, "Move layer up"));
    let up = attach_tooltip(up, "Move layer up", can_up);
    remember(ui, "simple.layer.up", &up);
    if can_up
        && up.clicked()
        && let Some(id) = active_id
    {
        actions.push(("layer.arrange.bringForward", json!({ "layer": id.0 })));
    }

    let can_add = editable && menus::is_enabled(app, "layer.new.layer");
    let add = paint_icon_button(ui, vec2(20.0, 20.0), "plus", 12.0, ButtonState { selected: false, enabled: can_add }, tokens);
    add.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, can_add, "New layer"));
    let add = attach_tooltip(add, "New layer", can_add);
    remember(ui, "simple.layer.add", &add);
    if can_add && add.clicked() {
        actions.push(("layer.new.layer", json!({})));
    }
}

fn simple_layer_opacity_row(
    ui: &mut Ui,
    doc: &photocraft_doc::Document,
    layer: &Layer,
    editable: bool,
    tokens: &Tokens,
    actions: &mut Vec<(&'static str, Value)>,
) {
    let is_bg = crate::doc_props_ui::is_background(doc, layer);
    let enabled = editable && !is_bg;
    let mut opacity = layer.opacity.clamp(0.0, 1.0);
    let gesture_id = layer_opacity_gesture(ui.ctx());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new("Opac").size(11.0).color(tokens.text_dim));
        let slider_w = (ui.available_width() - 36.0).max(60.0);
        let spec = SliderSpec { label: "Layer opacity", min: 0.0, max: 1.0, curve: None, reset: Some(1.0), wheel_step: Some(0.02), enabled };
        let resp = paint_horizontal_slider(ui, ui.scope_id().with("simple-layer-opacity"), slider_w, &mut opacity, spec, tokens);
        let tip = if is_bg { "Background layer opacity is locked" } else { "Active layer opacity" };
        let resp = attach_tooltip(resp, tip, enabled);
        remember(ui, "simple.layer.opacity", &resp);
        if resp.changed() && enabled {
            actions.push(("layer.setProps", json!({ "layer": layer.id.0, "opacity": opacity, "coalesce": format!("simple-layer-opacity:{gesture_id}") })));
            finish_layer_opacity_gesture(ui.ctx());
        }
        ui.label(RichText::new(format!("{:.0}%", opacity * 100.0)).font(theme::mono(10.5)).color(if enabled { tokens.text } else { tokens.text_dim }));
    });
}

fn simple_layer_row(ui: &mut Ui, depth: usize, layer: &Layer, state: ButtonState, tokens: &Tokens, actions: &mut Vec<(&'static str, Value)>) {
    let ButtonState { selected, enabled: editable } = state;
    let has_fx = layer_has_studio_fx(layer);
    let width = ui.available_width().max(40.0);
    let row_h = 22.0;
    let (row_rect, _) = ui.allocate_exact_size(vec2(width, row_h), Sense::hover());
    let base_id = ui.scope_id().with(("simple-layer-row", layer.id.0));
    let eye_rect = Rect::from_min_size(pos2(row_rect.left() + 2.0, row_rect.center().y - 9.0), vec2(18.0, 18.0));
    let body_rect = Rect::from_min_max(pos2(eye_rect.right() + 2.0, row_rect.top()), row_rect.max);

    let eye_resp = ui.interact(eye_rect, base_id.with("eye"), if editable { Sense::click() } else { Sense::hover() });
    let body_resp = ui.interact(body_rect, base_id.with("body"), Sense::click());

    if ui.is_rect_visible(row_rect) {
        let fill = if selected {
            tokens.accent_soft
        } else if body_resp.hovered() {
            tokens.hover
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(row_rect, CornerRadius::same(CHIP_RADIUS), fill);
        }
        if selected {
            ui.painter().rect_stroke(row_rect, CornerRadius::same(CHIP_RADIUS), Stroke::new(1.0, tokens.accent_border), StrokeKind::Inside);
        }
        let active_colors = selected.then(|| tokens.accent_soft_text_pair(tokens.card));
        let eye_icon = if layer.visible { "eye" } else { "eye-off" };
        let eye_tint = if let Some((fg, meta)) = active_colors {
            if editable && layer.visible { fg } else { meta }
        } else if editable && layer.visible {
            tokens.icon
        } else {
            tokens.text_faint
        };
        icons::paint(ui, eye_rect, eye_icon, 12.0, eye_tint);

        let fx_reserve = if has_fx { 24.0 } else { 0.0 };
        let indent = (depth.min(6) as f32) * 10.0;
        let text_left = body_rect.left() + 2.0 + indent;
        let text_w = (body_rect.right() - 4.0 - fx_reserve - text_left).max(12.0);
        let text_color = if let Some((fg, meta)) = active_colors {
            if layer.visible { fg } else { meta }
        } else if layer.visible {
            tokens.text
        } else {
            tokens.text_dim
        };
        let galley = crate::tab_strip::elided(ui, &layer.name, FontId::proportional(11.5), text_color, text_w);
        ui.painter().galley(pos2(text_left, row_rect.center().y - galley.size().y * 0.5), galley, text_color);

        if has_fx {
            let fx_rect = Rect::from_min_size(pos2(body_rect.right() - 22.0, row_rect.center().y - 7.0), vec2(20.0, 14.0));
            ui.painter().rect(fx_rect, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);
            ui.painter().text(fx_rect.center(), Align2::CENTER_CENTER, "FX", FontId::proportional(9.0), tokens.text_dim);
        }
    }

    eye_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, editable, layer.visible, "Toggle layer visibility"));
    let eye_tip = if layer.visible { "Hide layer" } else { "Show layer" };
    let eye_resp = attach_tooltip(eye_resp, eye_tip, editable);
    if editable && eye_resp.clicked() {
        actions.push(("layer.setProps", json!({ "layer": layer.id.0, "visible": !layer.visible })));
    }

    body_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, &layer.name));
    let body_resp = if has_fx {
        body_resp.on_hover_text(format!("{} - uses Studio blend mode, mask, or effects (preserved in Simple Mode)", layer.name))
    } else {
        body_resp
    };
    if body_resp.clicked() {
        actions.push(("layer.select", json!({ "layer": layer.id.0 })));
    }
}

fn dispatch_layer_actions(app: &mut PhotocraftApp, actions: Vec<(&'static str, Value)>) {
    for (id, params) in actions {
        if id == "layer.select" && app.ui.text_edit.is_some() {
            crate::type_tool::commit(app);
        }
        run_status(app, id, params);
    }
}

fn layer_has_studio_fx(layer: &Layer) -> bool {
    layer.blend != BlendMode::Normal || layer.mask.is_some() || layer.vector_mask.is_some() || !layer.effects.items.is_empty() || layer.clipped
}

const LAYER_OPACITY_GESTURE_KEY: &str = "komaphone-simple-layer-opacity-gesture";

fn layer_opacity_gesture(ctx: &egui::Context) -> u64 {
    let key = Id::unique(LAYER_OPACITY_GESTURE_KEY);
    let pass = ctx.cumulative_pass_nr();
    let pressed = ctx.input(|input| input.pointer.any_pressed());
    ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<(u64, u64)>(key);
        if pressed && state.1 != pass {
            state.0 = state.0.saturating_add(1);
            state.1 = pass;
        }
        state.0
    })
}

fn finish_layer_opacity_gesture(ctx: &egui::Context) {
    if !ctx.input(|input| input.pointer.any_down()) {
        ctx.data_mut(|data| {
            let state = data.get_temp_mut_or_default::<(u64, u64)>(Id::unique(LAYER_OPACITY_GESTURE_KEY));
            state.0 = state.0.saturating_add(1);
        });
    }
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

/// Studio Mode's 38 px single-row brush options bar. When a Blender brush is active, an inline
/// 5-pill preset strip plus `Tune` popover replaces Hardness/Smoothing in the exact same row.
pub fn studio_options_bar(app: &mut PhotocraftApp, ui: &mut Ui) {
    let tokens = Tokens::get(ui.ctx());
    let margin = Margin::symmetric(10, 0);
    egui::Panel::top("komaphone-brush-options").exact_size(STUDIO_OPTIONS_HEIGHT).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(margin)).show(
        ui,
        |ui| {
            paint_bottom_panel_edge(ui, margin, tokens.separator);
            crate::paint_mouse::sync_tool_brush(app);
            let before = app.session.tools.brush.clone();
            let mut brush = before.clone();
            let mut select_blender: Option<&'static str> = None;

            egui::ScrollArea::horizontal().id_salt("komaphone-studio-options-scroll").auto_shrink([false, false]).show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    studio_preset_button(app, ui, &tokens);
                    widgets::vline(ui, 18.0);
                    studio_size_control(ui, &mut brush.size, &tokens);
                    widgets::vline(ui, 18.0);
                    studio_opacity_control(ui, &mut brush.opacity, &tokens);
                    widgets::vline(ui, 18.0);

                    let current_preset = app.session.tools.current_preset.as_deref();
                    if app.ui.tool == Tool::Brush && brush.smudge.is_some() {
                        studio_blender_inline_strip(ui, &mut brush, current_preset, &tokens, &mut select_blender);
                    } else {
                        studio_standard_brush_controls(ui, app.ui.tool, &mut brush, current_preset, &tokens, &mut select_blender);
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let open = app.ui.panels.brush_settings;
                        let f5 = paint_pill_button(ui, "F5", open, true, &tokens);
                        f5.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, open, "Brush Settings"));
                        let f5 = attach_tooltip(f5, "Open Brush Settings (F5)", true);
                        remember(ui, "brush.settings", &f5);
                        if f5.clicked() {
                            app.ui.panels.brush_settings = !open;
                        }
                    });
                });
            });

            if let Some(name) = select_blender {
                crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &before);
                run_status(app, "tools.setBrush", json!({ "preset": name }));
            } else {
                crate::brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
            }
        },
    );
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
    let resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-size"), 88.0, size, spec, tokens);
    remember(ui, "studio.brush.size", &resp);
    widgets::compact_value_field(ui, size, 1.0..=MAX_BRUSH_SIZE, "", 46.0, 22.0).accessible_name("Brush size value");
    ui.label(RichText::new("px").size(11.0).color(tokens.text_dim));
}

fn studio_opacity_control(ui: &mut Ui, opacity: &mut f32, tokens: &Tokens) {
    ui.label(RichText::new("Opac").size(11.5).color(tokens.text_dim));
    let spec = SliderSpec { label: "Brush opacity", min: 0.0, max: 1.0, curve: None, reset: Some(1.0), wheel_step: Some(0.02), enabled: true };
    let resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-opacity"), 72.0, opacity, spec, tokens);
    remember(ui, "studio.brush.opacity", &resp);
    let mut pct = opacity.clamp(0.0, 1.0) * 100.0;
    if widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 46.0, 22.0).accessible_name("Brush opacity value").changed() {
        *opacity = (pct / 100.0).clamp(0.0, 1.0);
    }
}

fn studio_blender_inline_strip(
    ui: &mut Ui,
    brush: &mut BrushSettings,
    current_preset: Option<&str>,
    tokens: &Tokens,
    select_blender: &mut Option<&'static str>,
) {
    forget_rects(ui.ctx(), ["brush.blenders", "studio.brush.hardness", "studio.brush.smoothing"]);
    for (preset_name, _, tooltip) in crate::komaphone_world::BLENDER_PRESET_BUTTONS {
        let (short_label, slug) = blender_short_label_and_slug(preset_name);
        let selected = current_preset.is_some_and(|cur| cur.eq_ignore_ascii_case(preset_name));
        let resp = paint_pill_button(ui, short_label, selected, true, tokens);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, preset_name));
        let resp = attach_tooltip(resp, tooltip, true);
        remember(ui, &format!("studio.blender.{slug}"), &resp);
        if resp.clicked() {
            *select_blender = Some(preset_name);
        }
    }
    let tune_btn = paint_dropdown_pill(ui, "Tune", 64.0, true, tokens);
    tune_btn.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Tune blender"));
    let tune_btn = attach_tooltip(tune_btn, "Adjust blender strength, blur, radius, and color pickup", true);
    remember(ui, "studio.blender.tune", &tune_btn);
    if let Some(mut smudge) = brush.smudge {
        let mut changed = false;
        let mut disable = false;
        Popup::from_toggle_button_response(&tune_btn).close_behavior(PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            ui.set_min_width(216.0);
            ui.spacing_mut().item_spacing.y = 6.0;
            changed |= blender_tune_popup_body(ui, &mut smudge, tokens, &mut disable);
        });
        if disable {
            brush.smudge = None;
        } else if changed {
            brush.smudge = Some(smudge);
        }
    }
}

fn blender_tune_popup_body(ui: &mut Ui, smudge: &mut SmudgeSettings, tokens: &Tokens, disable: &mut bool) -> bool {
    let mut changed = false;
    changed |= popup_percent_slider(ui, "Strength", &mut smudge.smudge_length, 0.5, tokens);
    let mut blur = smudge.effective_blur_strength();
    if popup_percent_slider(ui, "Blur", &mut blur, 0.0, tokens) {
        smudge.blur_strength = Some(blur);
        changed = true;
    }
    changed |= popup_percent_slider(ui, "Radius", &mut smudge.smudge_radius, 0.5, tokens);
    changed |= popup_percent_slider(ui, "Color", &mut smudge.color_rate, 0.0, tokens);
    changed |= widgets::checkbox(ui, &mut smudge.sample_all_layers, "All layers").changed();
    ui.separator();
    if ui.button("Turn off blender").clicked() {
        *disable = true;
        ui.close();
    }
    changed
}

fn popup_percent_slider(ui: &mut Ui, label: &'static str, value: &mut f32, reset: f32, tokens: &Tokens) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (lr, _) = ui.allocate_exact_size(vec2(54.0, 20.0), Sense::hover());
        ui.painter().text(lr.left_center(), Align2::LEFT_CENTER, label, FontId::proportional(11.5), tokens.text_dim);
        let spec = SliderSpec { label, min: 0.0, max: 1.0, curve: None, reset: Some(reset), wheel_step: Some(0.02), enabled: true };
        changed |= paint_horizontal_slider(ui, ui.scope_id().with(("blender-tune", label)), 96.0, value, spec, tokens).changed();
        let mut pct = value.clamp(0.0, 1.0) * 100.0;
        if widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 44.0, 20.0).accessible_name(format!("{label} value")).changed() {
            *value = (pct / 100.0).clamp(0.0, 1.0);
            changed = true;
        }
    });
    changed
}

fn studio_standard_brush_controls(
    ui: &mut Ui,
    tool: Tool,
    brush: &mut BrushSettings,
    current_preset: Option<&str>,
    tokens: &Tokens,
    select_blender: &mut Option<&'static str>,
) {
    forget_rects(ui.ctx(), STUDIO_BLENDER_IDS.iter().copied());
    if tool != Tool::Pencil && matches!(brush.tip, TipShape::Round) {
        ui.label(RichText::new("Hard").size(11.5).color(tokens.text_dim));
        let spec = SliderSpec { label: "Brush hardness", min: 0.0, max: 1.0, curve: None, reset: Some(1.0), wheel_step: Some(0.05), enabled: true };
        let resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-hard"), 58.0, &mut brush.hardness, spec, tokens);
        remember(ui, "studio.brush.hardness", &resp);
        let mut pct = brush.hardness.clamp(0.0, 1.0) * 100.0;
        if widgets::compact_value_field(ui, &mut pct, 0.0..=100.0, "%", 42.0, 22.0).accessible_name("Brush hardness value").changed() {
            brush.hardness = (pct / 100.0).clamp(0.0, 1.0);
        }
        widgets::vline(ui, 18.0);
    } else {
        forget_rect(ui.ctx(), "studio.brush.hardness");
    }

    ui.label(RichText::new("Smooth").size(11.5).color(tokens.text_dim));
    let mut amount = if brush.smoothing.enabled { brush.smoothing.amount.clamp(0.0, 1.0) } else { 0.0 };
    let spec = SliderSpec { label: "Brush smoothing", min: 0.0, max: 1.0, curve: None, reset: Some(0.0), wheel_step: Some(0.05), enabled: true };
    let smooth_resp = paint_horizontal_slider(ui, ui.scope_id().with("studio-brush-smooth"), 58.0, &mut amount, spec, tokens);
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

    if tool == Tool::Brush {
        widgets::vline(ui, 18.0);
        let btn = paint_dropdown_pill(ui, "Blender", 84.0, false, tokens);
        btn.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Blender presets"));
        let btn = attach_tooltip(btn, "Pick a Krita-style Color Smudge / Blender preset", true);
        remember(ui, "brush.blenders", &btn);
        Popup::from_toggle_button_response(&btn).close_behavior(PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            ui.set_min_width(176.0);
            for (preset_name, _, tooltip) in crate::komaphone_world::BLENDER_PRESET_BUTTONS {
                let is_cur = current_preset.is_some_and(|cur| cur.eq_ignore_ascii_case(preset_name));
                if ui.add(egui::Button::selectable(is_cur, preset_name)).on_hover_text(tooltip).clicked() {
                    *select_blender = Some(preset_name);
                    ui.close();
                }
            }
        });
    } else {
        forget_rect(ui.ctx(), "brush.blenders");
    }
}

fn blender_short_label_and_slug(preset_name: &'static str) -> (&'static str, &'static str) {
    match preset_name {
        "Blender Blur" => ("Blur", "blur"),
        "Blender Basic" => ("Basic", "basic"),
        "Blender Knife Edge" => ("Knife", "knifeEdge"),
        "Blender Textured Soft" => ("Soft", "texturedSoft"),
        "Blender Rake" => ("Rake", "rake"),
        _ => (preset_name, "custom"),
    }
}

/// Studio Mode's 284 px resizable right dock: segmented `Color | Swatches` tab header with
/// Wheel/Cube toggle above the full PhotoCraft Layers panel.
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
            studio_sidebar_tabs(app, ui, &tokens);
            ui.add_space(6.0);
            let min_layers: f32 = if tokens.pro { 256.0 } else { 280.0 };
            if !app.ui.komaphone.studio_swatches_tab {
                let is_wheel = app.ui.color_panel.mode == ColorPanelMode::ColorWheel;
                let (extra, min_h, max_h) = if is_wheel { (48.0, 160.0, 244.0) } else { (16.0, 148.0, 220.0) };
                let fill: f32 = studio_sidebar_top_height(ui.available_height(), min_layers + extra, min_h, max_h);
                ui.data_mut(|data| data.insert_temp::<f32>(panels::color_field_fill_id(), fill));
                panels::color_panel_ui::panel(app, ui);
                if is_wheel {
                    ui.add_space(4.0);
                    studio_hex_rgb_readout(app, ui, &tokens);
                }
            } else {
                let swatch_h: f32 = studio_sidebar_top_height(ui.available_height(), min_layers + 26.0, 120.0, 248.0);
                bounded_swatches_panel(app, ui, swatch_h);
                ui.add_space(10.0);
            }
            ui.add_space(4.0);
            widgets::hairline(ui);
            ui.add_space(4.0);
            layers(app, ui);
        });
}

fn studio_sidebar_top_height(available: f32, reserve: f32, min_h: f32, max_h: f32) -> f32 {
    let avail = if available.is_finite() { available } else { max_h + reserve };
    (avail - reserve).clamp(min_h, max_h)
}

fn studio_sidebar_tabs(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
    let swatches_tab = app.ui.komaphone.studio_swatches_tab;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (outer, outer_resp) = ui.allocate_exact_size(vec2(148.0, CONTROL_HEIGHT), Sense::hover());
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
        color_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, !swatches_tab, "Color tab"));
        swatch_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, swatches_tab, "Swatches tab"));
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
                let mode_btn = paint_icon_button(ui, vec2(24.0, 24.0), icon_name, 14.0, ButtonState { selected: false, enabled: true }, tokens);
                mode_btn.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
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

fn studio_hex_rgb_readout(app: &mut PhotocraftApp, ui: &mut Ui, tokens: &Tokens) {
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

/// Clears stale tracked automation hit-rects belonging to the inactive drawing mode.
pub fn forget_mode_controls(ctx: &egui::Context, studio_mode: bool) {
    if studio_mode {
        forget_rects(ctx, SIMPLE_ONLY_IDS.iter().copied());
    } else {
        forget_rects(ctx, STUDIO_ONLY_IDS.iter().chain(STUDIO_ONLY_TOOL_IDS.iter()).copied());
    }
}

/// Clears every tracked automation hit-rect owned by Simple Mode, Studio Mode, and the mode toggle.
pub fn forget_all_studio_controls(ctx: &egui::Context) {
    forget_rects(ctx, MODE_TOGGLE_IDS.iter().chain(SIMPLE_ONLY_IDS.iter()).chain(STUDIO_ONLY_IDS.iter()).chain(STUDIO_ONLY_TOOL_IDS.iter()).copied());
}

// ------------------------------------------------------------------ Brush preset helpers

fn is_brush_tool(tool: Tool) -> bool {
    matches!(tool, Tool::Brush | Tool::Pencil | Tool::Eraser)
}

fn resolve_quick_brush_preset<'a>(presets: &'a [BrushPreset], candidates: &[&str]) -> Option<&'a str> {
    for candidate in candidates {
        if let Some(found) = presets.iter().find(|preset| preset.name.eq_ignore_ascii_case(candidate)) {
            return Some(found.name.as_str());
        }
    }
    for candidate in candidates {
        let needle = candidate.to_ascii_lowercase();
        if let Some(found) = presets.iter().find(|preset| preset.name.to_ascii_lowercase().contains(&needle)) {
            return Some(found.name.as_str());
        }
    }
    None
}

fn active_quick_brush(app: &PhotocraftApp) -> Option<&'static str> {
    match app.ui.tool {
        Tool::Eraser => Some("eraser"),
        Tool::Pencil => Some("pencil"),
        Tool::Brush if app.session.tools.brush.smudge.is_some() => Some("blender"),
        Tool::Brush => {
            let current = app.session.tools.current_preset.as_deref()?;
            let presets = &app.session.tools.presets;
            for qb in QUICK_BRUSHES {
                if qb.tool == Tool::Brush
                    && qb.slug != "blender"
                    && resolve_quick_brush_preset(presets, qb.candidates).is_some_and(|name| name.eq_ignore_ascii_case(current))
                {
                    return Some(qb.slug);
                }
            }
            None
        }
        _ => None,
    }
}

fn apply_quick_brush(app: &mut PhotocraftApp, qb: QuickBrush) {
    crate::tool_memory::select(app, qb.tool);
    crate::paint_mouse::sync_tool_brush(app);
    if qb.tool == Tool::Eraser {
        return;
    }
    let resolved = resolve_quick_brush_preset(&app.session.tools.presets, qb.candidates).map(str::to_owned);
    let params = match resolved {
        Some(name) => json!({ "preset": name }),
        None => fallback_quick_brush_params(qb.slug),
    };
    run_status(app, "tools.setBrush", params);
}

fn fallback_quick_brush_params(slug: &str) -> Value {
    match slug {
        "ink" => {
            json!({ "reset": true, "brush": { "size": 6.0, "hardness": 1.0, "opacity": 1.0, "flow": 1.0, "spacing": 0.08, "smoothing": { "enabled": true, "amount": 0.25 } } })
        }
        "marker" => json!({ "reset": true, "brush": { "size": 24.0, "hardness": 0.9, "opacity": 0.9, "flow": 1.0, "spacing": 0.08 } }),
        "pencil" => json!({ "reset": true, "brush": { "size": 4.0, "hardness": 0.85, "opacity": 0.9, "flow": 0.85, "spacing": 0.1 } }),
        "soft" => json!({ "reset": true, "brush": { "size": 42.0, "hardness": 0.0, "opacity": 0.85, "flow": 0.8, "spacing": 0.15 } }),
        "airbrush" => {
            json!({ "reset": true, "brush": { "size": 72.0, "hardness": 0.0, "opacity": 1.0, "flow": 0.12, "spacing": 0.1, "buildUp": true, "buildUpRate": 25.0 } })
        }
        "blender" => json!({ "brush": { "hardness": 0.2, "opacity": 1.0 } }),
        _ => json!({}),
    }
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

fn paint_vertical_slider_column(ui: &Ui, col_rect: Rect, header: (&str, &str), value: &mut f32, spec: SliderSpec, tokens: &Tokens) -> Response {
    let (caption, readout) = header;
    let value_color = if spec.enabled { tokens.text } else { tokens.text_dim };
    if ui.is_rect_visible(col_rect) {
        ui.painter().text(pos2(col_rect.center().x, col_rect.top() + 6.0), Align2::CENTER_CENTER, caption, FontId::proportional(10.5), tokens.text_dim);
        ui.painter().text(pos2(col_rect.center().x, col_rect.top() + 19.0), Align2::CENTER_CENTER, readout, FontId::proportional(9.5), value_color);
    }

    let hit_rect = Rect::from_min_max(pos2(col_rect.left(), col_rect.top() + 28.0), col_rect.max);
    let sense = if spec.enabled { Sense::click_and_drag() } else { Sense::hover() };
    let mut resp = ui.interact(hit_rect, ui.scope_id().with(("simple-vslider", spec.label)), sense);
    let track = Rect::from_center_size(hit_rect.center(), vec2(6.0, (hit_rect.height() - 12.0).max(12.0)));
    let (lo, hi) = (spec.min, spec.max);

    if spec.enabled
        && (resp.dragged() || resp.clicked())
        && let Some(pos) = resp.interact_pointer_pos()
        && track.height() > 0.0
        && hi > lo
    {
        let frac = ((track.bottom() - pos.y) / track.height()).clamp(0.0, 1.0);
        let next = curve_value(frac, lo, hi, spec.curve);
        if (next - *value).abs() > f32::EPSILON {
            *value = next;
            resp.mark_changed();
        }
    }
    apply_slider_gestures(ui, &mut resp, value, spec);

    if ui.is_rect_visible(hit_rect) {
        let p = ui.painter();
        let frac = curve_fraction(*value, lo, hi, spec.curve);
        let knob_y = track.bottom() - frac * track.height();
        p.rect(track, CornerRadius::same(CHIP_RADIUS), tokens.field, Stroke::new(1.0, tokens.field_border), StrokeKind::Inside);
        let filled = Rect::from_min_max(pos2(track.left(), knob_y), track.max);
        let accent = if spec.enabled { tokens.accent } else { tokens.text_faint };
        if filled.height() > 0.5 {
            p.rect_filled(filled, CornerRadius::same(CHIP_RADIUS), accent);
        }
        let thumb = Rect::from_center_size(pos2(track.center().x, knob_y), vec2(18.0, 8.0));
        let thumb_fill = slider_thumb_fill(&resp, spec.enabled, tokens);
        p.rect(thumb, CornerRadius::same(2), thumb_fill, Stroke::new(1.0, tokens.chrome), StrokeKind::Outside);
    }

    resp.widget_info(|| egui::WidgetInfo::slider(spec.enabled, f64::from(*value), spec.label));
    resp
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

fn paint_segment(ui: &Ui, rect: Rect, resp: &Response, label: &str, state: ButtonState, tokens: &Tokens) {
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

fn paint_icon_button(ui: &mut Ui, size: Vec2, icon_name: &str, icon_size: f32, state: ButtonState, tokens: &Tokens) -> Response {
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

fn attach_tooltip(resp: Response, tip: &str, enabled: bool) -> Response {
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

fn format_compact_px(size: f32) -> String {
    let clamped = if size.is_finite() && size > 0.0 { size.round() } else { 0.0 };
    if clamped >= 1000.0 { format!("{clamped:.0}") } else { format!("{clamped:.0} px") }
}

fn rgb_to_bytes(rgb: [f32; 3]) -> [u8; 3] {
    rgb.map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5).clamp(0.0, 255.0) as u8)
}

fn rgba_to_color32(c: [f32; 4]) -> Color32 {
    let [r, g, b] = rgb_to_bytes([c[0], c[1], c[2]]);
    Color32::from_rgb(r, g, b)
}

fn run_status(app: &mut PhotocraftApp, id: &str, params: Value) {
    if let Err(error) = app.run(id, params) {
        app.ui.status = error;
        app.ui.status_error = true;
    }
}

fn invoke_status(app: &mut PhotocraftApp, ctx: &egui::Context, id: &str, params: Value) {
    if let Err(error) = menus::invoke(app, ctx, id, params) {
        app.ui.status = error;
        app.ui.status_error = true;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use egui::{Modifiers, Pos2, Rect, vec2};
    use photocraft_engine::Session;
    use serde_json::json;

    use crate::canvas::ToolEvent;
    use crate::komaphone_workspace::TOOLS;
    use crate::panels;
    use crate::state::TextEdit;
    use crate::{PhotocraftApp, Services, Tool, brush_resize};

    use super::{
        QUICK_BRUSHES, SIMPLE_TOOLS, STUDIO_ONLY_TOOL_IDS, STUDIO_OPTIONS_HEIGHT, can_switch_mode, curve_fraction, curve_value, resolve_quick_brush_preset,
        set_studio_mode, simple_sidebar, simple_sidebar_heights, studio_sidebar, studio_sidebar_top_height, studio_tools_rail_min_height,
    };

    #[test]
    fn simple_tools_has_six_unique_entries_and_matches_hidden_tool_ids() {
        assert_eq!(SIMPLE_TOOLS.len(), 6);
        let mut seen = HashSet::new();
        for &(tool, label) in SIMPLE_TOOLS {
            assert!(seen.insert(tool), "duplicate tool in SIMPLE_TOOLS: {tool:?}");
            assert!(TOOLS.contains(&(tool, label)), "SIMPLE_TOOLS entry ({tool:?}, {label}) missing from TOOLS");
        }
        let hidden_tools: Vec<String> = TOOLS.iter().filter(|(tool, _)| !seen.contains(tool)).map(|(_, label)| format!("tool.{label}")).collect();
        assert_eq!(hidden_tools.len(), 8);
        for id in hidden_tools {
            assert!(STUDIO_ONLY_TOOL_IDS.contains(&id.as_str()), "missing hidden Studio tool id {id}");
        }
    }

    #[test]
    fn can_switch_mode_blocks_during_active_edits_and_resizes() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.tool = Tool::Brush;
        assert!(can_switch_mode(&app));

        app.ui.world.blender_active = true;
        assert!(!can_switch_mode(&app));
        app.ui.world.blender_active = false;
        assert!(can_switch_mode(&app));

        app.ui.text_edit = Some(TextEdit {
            layer: 1,
            document: None,
            caret: 0,
            anchor: 0,
            session: "s".into(),
            created: false,
            mask: false,
            dragging: false,
            resize: None,
            preedit: None,
        });
        assert!(!can_switch_mode(&app));
        app.ui.text_edit = None;
        assert!(can_switch_mode(&app));

        assert!(brush_resize::pointer(&mut app, ToolEvent::Down { x: 10.0, y: 10.0, pressure: 1.0 }, Modifiers::NONE, true));
        assert!(app.brush_resize.is_some());
        assert!(!can_switch_mode(&app));
        app.brush_resize = None;
        assert!(can_switch_mode(&app));
    }

    #[test]
    fn set_studio_mode_maps_lasso_to_brush_without_mutating_brush() {
        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.studio_mode = true;
        app.ui.tool = Tool::Lasso;
        app.session.tools.brush.size = 37.5;
        app.session.tools.brush.opacity = 0.62;
        app.session.tools.brush.hardness = 0.45;

        set_studio_mode(&mut app, false);
        assert!(!app.ui.komaphone.studio_mode);
        assert_eq!(app.ui.tool, Tool::Brush);
        assert_eq!(app.session.tools.brush.size, 37.5);
        assert_eq!(app.session.tools.brush.opacity, 0.62);
        assert_eq!(app.session.tools.brush.hardness, 0.45);

        app.ui.tool = Tool::Eraser;
        set_studio_mode(&mut app, true);
        assert!(app.ui.komaphone.studio_mode);
        assert_eq!(app.ui.tool, Tool::Eraser);
        set_studio_mode(&mut app, false);
        assert!(!app.ui.komaphone.studio_mode);
        assert_eq!(app.ui.tool, Tool::Eraser);

        app.ui.world.blender_active = true;
        set_studio_mode(&mut app, true);
        assert!(!app.ui.komaphone.studio_mode, "blocked switch must leave studio_mode unchanged");
    }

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
    fn quick_brush_pills_resolve_distinct_builtin_presets() {
        let session = Session::new();
        let mut resolved = HashSet::new();
        for qb in QUICK_BRUSHES.iter().filter(|qb| !qb.candidates.is_empty()) {
            let name = resolve_quick_brush_preset(&session.tools.presets, qb.candidates).expect("builtin preset match");
            assert!(resolved.insert(name.to_owned()), "duplicate preset {name} for quick brush {}", qb.slug);
        }
    }

    #[test]
    fn sidebar_writes_f32_color_field_fill_and_preserves_720p_layers_budget() {
        let (party_w, party_s) = simple_sidebar_heights(510.0, true);
        assert!(510.0 - 80.0 - party_w - party_s >= 129.9, "party 720p layers budget too small: wheel={party_w}, swatch={party_s}");
        assert_eq!(simple_sidebar_heights(760.0, false), (268.0, 122.0));
        assert_eq!(simple_sidebar_heights(684.0, true), (246.0, 112.0));
        assert!(studio_sidebar_top_height(536.0, 256.0 + 48.0, 160.0, 244.0) <= 232.0);
        assert_eq!(studio_sidebar_top_height(716.0, 256.0 + 48.0, 160.0, 244.0), 244.0);

        let mut app = PhotocraftApp::new(Session::new(), Services::default());
        app.ui.komaphone.enabled = true;
        app.run("file.new", json!({"width": 256, "height": 256})).unwrap();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        for studio in [false, true] {
            app.ui.komaphone.studio_mode = studio;
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, app.ui.theme);
            ctx.run_ui(egui::RawInput { screen_rect: Some(screen), ..Default::default() }, |ui| {
                if studio {
                    studio_sidebar(&mut app, ui);
                } else {
                    simple_sidebar(&mut app, ui);
                }
            })
            .textures_delta
            .clear();
            let id = panels::color_field_fill_id();
            assert!(ctx.data(|d| d.get_temp::<f32>(id)).is_some(), "expected f32 color_field_fill_id (studio={studio})");
            assert!(ctx.data(|d| d.get_temp::<f64>(id)).is_none(), "unexpected f64 color_field_fill_id (studio={studio})");
        }
    }
}
