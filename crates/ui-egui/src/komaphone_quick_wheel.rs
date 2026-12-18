//! Krita-style direct right-click Quick Wheel (Pop-Up Palette) for Komaphone.
//!
//! Renders a flat matte circular palette centered under the cursor (clamped to
//! the viewport) with an inner hue ring, a rotating saturation/value triangle
//! driven by [`photocraft_color::convert`], eight radial favorite brush slots,
//! and an attached bottom dock holding six recent color swatches, quick Size
//! and Opacity sliders, and an `All Brushes...` button.
//!
//! Interaction is hybrid sticky click-toggle plus radial flick:
//! - Holding the secondary mouse button past `12 pt` from the press origin
//!   selects the radial brush sector under the flick angle and applies + closes
//!   on release.
//! - Releasing within `12 pt` (or opening from a secondary-click release or the
//!   control channel) leaves the wheel open in sticky mode until `Escape`, a
//!   second right-click inside, window focus loss, `All Brushes...`, or a click
//!   outside.
//! - An outside primary press sets `consumed_dismiss_press` so the canvas never
//!   paints a stray dot on dismissal (see [`should_block_canvas_press`]).

use std::array;
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, TAU};

use egui::text::{LayoutJob, TextWrapping};
use egui::{
    Align, Align2, Area, Color32, Context, CornerRadius, CursorIcon, Event, FontId, Frame, Id, Key, Layout, Margin, Mesh, Order, PointerButton, Pos2, Rect,
    Role, Sense, Shadow, Stroke, StrokeKind, Ui, UiBuilder, Vec2, WidgetInfo, pos2, vec2,
};
use photocraft_color::convert::{hsb_to_rgb, rgb_to_hsb};
use photocraft_engine::paint::{BrushPreset, MAX_BRUSH_SIZE};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::color_panel_ui::{rgb32, set_color, triangle_sv};
use crate::komaphone_workspace::{forget_rects, is_blender_preset, remember_rect};
use crate::komaphone_world::{WorldTool, refresh_locked_width_from_brush, select_world_tool_kind};
use crate::theme::Tokens;
use crate::{PhotocraftApp, Tool, brush_panel, brush_picker, canvas_popup, color_hud, icons, paint_mouse, tool_memory, widgets};

pub const WHEEL_RADIUS: f32 = 148.0; // ~296 pt diameter
/// Shared capacity for recent colors across the right dock and Quick Wheel.
pub const RECENT_COLOR_LIMIT: usize = 20;
/// Number of most-recent swatches displayed in the Quick Wheel's compact bottom row.
pub const QUICK_WHEEL_RECENT_SLOTS: usize = 6;
pub const FAVORITE_SLOT_COUNT: usize = 8;

const EDGE_PAD: f32 = 8.0;
const SIDE_CLEARANCE: f32 = WHEEL_RADIUS + EDGE_PAD;
const TOP_CLEARANCE: f32 = WHEEL_RADIUS + EDGE_PAD;

const HUE_INNER_R: f32 = 56.0;
const HUE_OUTER_R: f32 = 72.0;
const HUE_SEGMENTS: u32 = 60;
const TRI_RADIUS: f32 = HUE_INNER_R - 3.0;
const SEP_RING_R: f32 = 79.0;
const SLOT_RING_R: f32 = 110.0;
const SLOT_RADIUS: f32 = 24.0;
const FLICK_THRESHOLD: f32 = 12.0;

const DOCK_WIDTH: f32 = 228.0;
const DOCK_GAP: f32 = 8.0;
const DOCK_PAD_X: i8 = 10;
const DOCK_PAD_TOP: i8 = 8;
const DOCK_PAD_BOTTOM: i8 = 6;
const RECENT_DOT_RADIUS: f32 = 9.0;
const RECENT_DOT_GAP: f32 = 10.0;
const RECENT_ROW_H: f32 = 20.0;
const HAIRLINE_ROW_H: f32 = 5.0;
const SLIDER_ROW_H: f32 = 18.0;
const SLIDER_ROW_GAP: f32 = 2.0;
const BUTTON_TOP_GAP: f32 = 5.0;
const ALL_BRUSHES_H: f32 = 20.0;
const DOCK_HEIGHT: f32 = DOCK_PAD_TOP as f32
    + RECENT_ROW_H
    + HAIRLINE_ROW_H
    + SLIDER_ROW_H
    + SLIDER_ROW_GAP
    + SLIDER_ROW_H
    + BUTTON_TOP_GAP
    + ALL_BRUSHES_H
    + DOCK_PAD_BOTTOM as f32;
const BOTTOM_CLEARANCE: f32 = WHEEL_RADIUS + DOCK_GAP + DOCK_HEIGHT + EDGE_PAD;

const LABEL_COL_W: f32 = 34.0;
const SLIDER_COL_W: f32 = 122.0;
const READOUT_COL_W: f32 = 44.0;
const SLIDER_SIZE_MIN: f32 = 1.0;
const SLIDER_SIZE_MAX: f32 = 500.0;
const SLIDER_SIZE_CURVE: f32 = 3.0;
const SLIDER_SIZE_RESET: f32 = 20.0;
const SLIDER_OPACITY_RESET: f32 = 1.0;

const RECENT_COLOR_EPS: f32 = 0.015;
const DRAG_NONE: u8 = 0;
const DRAG_HUE: u8 = 1;
const DRAG_SV: u8 = 2;

const CONTROL_IDS: [&str; 18] = [
    "quickWheel.panel",
    "quickWheel.slot.0",
    "quickWheel.slot.1",
    "quickWheel.slot.2",
    "quickWheel.slot.3",
    "quickWheel.slot.4",
    "quickWheel.slot.5",
    "quickWheel.slot.6",
    "quickWheel.slot.7",
    "quickWheel.recent.0",
    "quickWheel.recent.1",
    "quickWheel.recent.2",
    "quickWheel.recent.3",
    "quickWheel.recent.4",
    "quickWheel.recent.5",
    "quickWheel.size",
    "quickWheel.opacity",
    "quickWheel.allBrushes",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuickWheelTarget {
    #[default]
    Document,
    World,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickWheelState {
    #[serde(skip)]
    pub open: bool,
    #[serde(skip)]
    pub center: [f32; 2],
    #[serde(skip)]
    pub press_origin: [f32; 2],
    #[serde(skip)]
    pub rmb_held: bool,
    #[serde(skip)]
    pub flicked: bool,
    #[serde(skip)]
    pub hovered_slot: Option<usize>,
    #[serde(skip)]
    pub target: QuickWheelTarget,
    #[serde(skip)]
    pub cached_hue: f32,
    #[serde(skip)]
    pub cached_sat: f32,
    #[serde(skip)]
    pub active_drag: u8,
    /// Last 20 distinct RGB colors used/picked (shared with the stacked right dock).
    pub recent_colors: Vec<[f32; 3]>,
    /// Optional custom favorite brush preset names (up to 8); empty uses defaults.
    pub favorites: Vec<String>,
    /// True during the frame when an outside primary press dismissed the wheel so
    /// the canvas never paints a stray dot.
    #[serde(skip)]
    pub consumed_dismiss_press: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind {
    HardRound,
    SoftRound,
    Pencil,
    Ink,
    Chalk,
    Airbrush,
    Watercolor,
    Eraser,
    Custom,
}

#[derive(Clone, Copy)]
struct DefaultSlot {
    name: &'static str,
    short: &'static str,
    query: &'static str,
    icon: &'static str,
    kind: SlotKind,
}

const DEFAULT_SLOTS: [DefaultSlot; FAVORITE_SLOT_COUNT] = [
    DefaultSlot { name: "Hard Round", short: "Hard", query: "Hard Round", icon: "brush", kind: SlotKind::HardRound },
    DefaultSlot { name: "Soft Round", short: "Soft", query: "Soft Round", icon: "circle-dashed", kind: SlotKind::SoftRound },
    DefaultSlot { name: "Pencil", short: "Pencil", query: "Pencil", icon: "pencil", kind: SlotKind::Pencil },
    DefaultSlot { name: "Ink", short: "Ink", query: "Ink", icon: "pen-tool", kind: SlotKind::Ink },
    DefaultSlot { name: "Chalk", short: "Chalk", query: "Chalk", icon: "sparkles", kind: SlotKind::Chalk },
    DefaultSlot { name: "Airbrush", short: "Air", query: "Airbrush", icon: "cloud", kind: SlotKind::Airbrush },
    DefaultSlot { name: "Watercolor", short: "Water", query: "Watercolor Wash", icon: "droplet", kind: SlotKind::Watercolor },
    DefaultSlot { name: "Eraser", short: "Erase", query: "Eraser", icon: "eraser", kind: SlotKind::Eraser },
];

struct ResolvedSlot {
    full_name: String,
    short_label: String,
    icon: &'static str,
    preset_name: Option<String>,
    kind: SlotKind,
    active: bool,
}

#[derive(Clone, Copy)]
struct WheelLayout {
    center: Pos2,
    circle: Rect,
    dock: Rect,
    bounding: Rect,
}

#[derive(Clone, Copy)]
struct WheelColor {
    hue: f32,
    sat: f32,
    val: f32,
    tri: [Pos2; 3],
}

#[derive(Clone, Copy)]
struct FrameInput {
    frame: u64,
    primary_down: bool,
    primary_pressed: bool,
    sec_down: bool,
    sec_pressed: bool,
    sec_released: bool,
    any_pressed: bool,
    escape: bool,
    focus_lost: bool,
    hover_pos: Option<Pos2>,
    interact_pos: Option<Pos2>,
}

fn wheel_id() -> Id {
    Id::unique("komaphone-quick-wheel")
}

fn opened_frame_id() -> Id {
    wheel_id().with("opened-frame")
}

fn dismiss_frame_id() -> Id {
    wheel_id().with("dismiss-frame")
}

fn color_dirty_id() -> Id {
    wheel_id().with("color-dirty")
}

fn controls_active_id() -> Id {
    wheel_id().with("controls-active")
}

fn color_gesture_id(ctx: &Context) -> u64 {
    ctx.input(|i| i.pointer.press_start_time()).map_or(0, f64::to_bits)
}

/// Opens the Quick Wheel centered near `pos` (clamped inside the viewport) for `target`.
pub fn open(app: &mut PhotocraftApp, ctx: &Context, pos: [f32; 2], target: QuickWheelTarget) {
    brush_picker::close(&mut app.ui);
    color_hud::close(&mut app.ui);

    let screen = ctx.content_rect();
    let clamped = clamp_center(screen, pos);
    let origin = if pos[0].is_finite() && pos[1].is_finite() { pos } else { clamped };
    let rmb_held = ctx.input(|i| i.pointer.secondary_down() || i.pointer.button_pressed(PointerButton::Secondary));
    let fg = sanitize_rgb([app.session.tools.foreground[0], app.session.tools.foreground[1], app.session.tools.foreground[2]]);
    let [h, s, v] = rgb_to_hsb(fg);

    let state = &mut app.ui.komaphone.quick_wheel;
    state.open = true;
    state.center = clamped;
    state.press_origin = origin;
    state.rmb_held = rmb_held;
    state.flicked = false;
    state.hovered_slot = None;
    state.target = target;
    state.active_drag = DRAG_NONE;
    state.consumed_dismiss_press = false;
    if s > 1e-4 && v > 1e-4 && h.is_finite() {
        state.cached_hue = h.rem_euclid(360.0);
    } else if !state.cached_hue.is_finite() {
        state.cached_hue = 0.0;
    }
    if v > 1e-4 && s.is_finite() {
        state.cached_sat = s.clamp(0.0, 1.0);
    } else if !state.cached_sat.is_finite() {
        state.cached_sat = 0.0;
    }

    canvas_popup::mark_open(ctx, wheel_id());
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|d| {
        d.insert_temp(opened_frame_id(), frame);
        d.remove::<u64>(dismiss_frame_id());
        d.remove::<bool>(color_dirty_id());
    });
    ctx.request_repaint();
}

/// Closes the Quick Wheel and clears its transient interaction state and control rects.
///
/// Leaves `consumed_dismiss_press` intact so callers dismissing on an outside
/// primary press can shield the canvas from painting a stray dot.
pub fn close(app: &mut PhotocraftApp, ctx: &Context) {
    let state = &mut app.ui.komaphone.quick_wheel;
    state.open = false;
    state.rmb_held = false;
    state.flicked = false;
    state.hovered_slot = None;
    state.active_drag = DRAG_NONE;
    ctx.data_mut(|d| d.remove::<bool>(color_dirty_id()));
    forget_controls(ctx);
    ctx.request_repaint();
}

/// Inserts `rgb` at the front of `state.recent_colors`, deduplicating close
/// entries and capping length at [`RECENT_COLOR_LIMIT`].
pub fn record_recent_color(state: &mut QuickWheelState, rgb: [f32; 3]) {
    if !rgb.iter().all(|c| c.is_finite()) {
        return;
    }
    let clamped = [rgb[0].clamp(0.0, 1.0), rgb[1].clamp(0.0, 1.0), rgb[2].clamp(0.0, 1.0)];
    state.recent_colors.retain(|existing| existing.iter().all(|c| c.is_finite()) && !colors_close(*existing, clamped));
    state.recent_colors.insert(0, clamped);
    state.recent_colors.truncate(RECENT_COLOR_LIMIT);
}

/// Clears all recorded recent colors shared between the Quick Wheel and stacked right dock.
pub fn clear_recent_colors(state: &mut QuickWheelState) {
    state.recent_colors.clear();
}

/// Returns `true` while the Quick Wheel should block canvas press handling.
///
/// Because [`show`] runs *after* the canvas in the frame loop, `open` protects
/// the dismissal-press frame itself and `consumed_dismiss_press` protects any
/// `request_discard` layout retry pass and the following frame(s) until the
/// primary button is released, so an outside click never leaves a stray dot.
pub fn should_block_canvas_press(app: &PhotocraftApp) -> bool {
    app.ui.komaphone.quick_wheel.open || app.ui.komaphone.quick_wheel.consumed_dismiss_press
}

/// Removes all Quick Wheel automation control rectangles from `ctx`.
pub fn forget_controls(ctx: &Context) {
    forget_rects(ctx, CONTROL_IDS);
    ctx.data_mut(|d| d.remove::<bool>(controls_active_id()));
}

/// Draws and updates the Quick Wheel when open, and releases any completed
/// dismissal-press guard when closed.
pub fn show(app: &mut PhotocraftApp, ctx: &Context) {
    let input = read_input(ctx);

    if !app.ui.komaphone.quick_wheel.open {
        clear_stale_dismiss_and_controls(app, ctx, input.frame, input.primary_down);
        return;
    }

    app.ui.komaphone.quick_wheel.consumed_dismiss_press = false;
    let target = app.ui.komaphone.quick_wheel.target;
    if input.escape || input.focus_lost || !target_is_valid(app, target) {
        close(app, ctx);
        return;
    }

    let opening_frame = ctx.data(|d| d.get_temp::<u64>(opened_frame_id())) == Some(input.frame);
    if app.ui.komaphone.quick_wheel.rmb_held && handle_rmb_hold(app, ctx, &input, opening_frame, target) {
        return;
    }

    let screen = ctx.content_rect();
    let mut layout = wheel_layout(screen, app.ui.komaphone.quick_wheel.center);
    app.ui.komaphone.quick_wheel.center = [layout.center.x, layout.center.y];

    let mut rmb_held = app.ui.komaphone.quick_wheel.rmb_held;
    if !rmb_held {
        match handle_sticky_dismiss(app, ctx, &input, &layout, opening_frame, target) {
            DismissOutcome::Keep => {}
            DismissOutcome::Repositioned => {
                layout = wheel_layout(screen, app.ui.komaphone.quick_wheel.center);
                app.ui.komaphone.quick_wheel.center = [layout.center.x, layout.center.y];
                rmb_held = app.ui.komaphone.quick_wheel.rmb_held;
            }
            DismissOutcome::Closed => return,
        }
    }

    let mut color = sync_wheel_color(app, layout.center);
    if !rmb_held {
        update_circle_interaction(app, ctx, &input, &layout, target, &mut color);
    }

    let slots: [ResolvedSlot; FAVORITE_SLOT_COUNT] = array::from_fn(|i| resolve_slot(app, target, i));
    let tokens = Tokens::get(ctx);
    let hovered_slot = app.ui.komaphone.quick_wheel.hovered_slot;
    let flicked = app.ui.komaphone.quick_wheel.flicked;

    let open_all_brushes = Area::new(wheel_id())
        .order(Order::Foreground)
        .fixed_pos(layout.bounding.min)
        .constrain(false)
        .show(ctx, |ui| {
            ui.set_min_size(layout.bounding.size());
            ui.interact(layout.circle, wheel_id().with("wheel"), Sense::click_and_drag());
            paint_wheel_body(ui, screen, &layout, &tokens, &color);
            if rmb_held
                && flicked
                && let Some(idx) = hovered_slot
            {
                paint_flick_indicator(ui.painter(), layout.center, idx, &tokens);
            }
            paint_slots(ui, screen, layout.center, &slots, hovered_slot, &tokens);
            let open_picker = paint_dock(app, ui, screen, &layout, &tokens);
            if let Some(idx) = hovered_slot
                && let Some(slot) = slots.get(idx)
            {
                paint_slot_tooltip(ui, screen, &layout, &tokens, &slot.full_name, rmb_held && flicked);
            }
            open_picker
        })
        .inner;

    if open_all_brushes {
        close(app, ctx);
        brush_picker::open(&mut app.ui, ctx, [layout.center.x, layout.center.y]);
    } else {
        remember_rect(ctx, screen, "quickWheel.panel", layout.bounding);
        ctx.data_mut(|d| d.insert_temp(controls_active_id(), true));
    }
}

fn read_input(ctx: &Context) -> FrameInput {
    let frame = ctx.cumulative_frame_nr();
    ctx.input(|i| FrameInput {
        frame,
        primary_down: i.pointer.primary_down(),
        primary_pressed: i.pointer.button_pressed(PointerButton::Primary),
        sec_down: i.pointer.secondary_down(),
        sec_pressed: i.pointer.button_pressed(PointerButton::Secondary),
        sec_released: i.pointer.button_released(PointerButton::Secondary),
        any_pressed: i.pointer.any_pressed(),
        escape: i.key_pressed(Key::Escape),
        focus_lost: i.events.iter().any(|e| matches!(e, Event::WindowFocused(false))) || i.viewport().focused == Some(false),
        hover_pos: i.pointer.hover_pos(),
        interact_pos: i.pointer.interact_pos(),
    })
}

fn clear_stale_dismiss_and_controls(app: &mut PhotocraftApp, ctx: &Context, frame: u64, primary_down: bool) {
    if app.ui.komaphone.quick_wheel.consumed_dismiss_press {
        let dismiss_frame = ctx.data(|d| d.get_temp::<u64>(dismiss_frame_id()));
        if dismiss_frame != Some(frame) && !primary_down {
            app.ui.komaphone.quick_wheel.consumed_dismiss_press = false;
            ctx.data_mut(|d| d.remove::<u64>(dismiss_frame_id()));
        }
    }
    if ctx.data(|d| d.get_temp::<bool>(controls_active_id())).unwrap_or(false) {
        forget_controls(ctx);
    }
}

fn target_is_valid(app: &PhotocraftApp, target: QuickWheelTarget) -> bool {
    match target {
        QuickWheelTarget::World => app.ui.world.open,
        QuickWheelTarget::Document => {
            app.ui.komaphone.enabled
                && !app.ui.world.open
                && !app.ui.canvas.open
                && !app.ui.gallery.open
                && !app.ui.komaphone.home_open
                && !crate::komaphone_rooms::is_lobby_active(app)
                && !crate::komaphone_game_view::has_reveal(app)
        }
    }
}

/// Returns `true` if the wheel closed during the secondary-button hold/flick.
fn handle_rmb_hold(app: &mut PhotocraftApp, ctx: &Context, input: &FrameInput, opening_frame: bool, target: QuickWheelTarget) -> bool {
    let pointer = input.hover_pos.or(input.interact_pos).filter(|p| p.is_finite());
    if let Some(p) = pointer {
        let state = &mut app.ui.komaphone.quick_wheel;
        let origin = pos2(state.press_origin[0], state.press_origin[1]);
        let delta = p - origin;
        if delta.is_finite() && delta.length() > FLICK_THRESHOLD {
            state.flicked = true;
            state.hovered_slot = Some(slot_for_angle(delta.y.atan2(delta.x)));
        } else if state.flicked {
            state.hovered_slot = None;
        }
    }

    if input.sec_released || (!input.sec_down && !opening_frame) {
        let flicked = app.ui.komaphone.quick_wheel.flicked;
        let chosen = app.ui.komaphone.quick_wheel.hovered_slot;
        if flicked {
            close(app, ctx);
            if let Some(slot) = chosen {
                apply_slot(app, target, slot);
            }
            return true;
        }
        app.ui.komaphone.quick_wheel.rmb_held = false;
    } else {
        ctx.request_repaint();
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DismissOutcome {
    Keep,
    Repositioned,
    Closed,
}

fn handle_sticky_dismiss(
    app: &mut PhotocraftApp,
    ctx: &Context,
    input: &FrameInput,
    layout: &WheelLayout,
    opening_frame: bool,
    target: QuickWheelTarget,
) -> DismissOutcome {
    let press_pos = input.interact_pos.or(input.hover_pos).filter(|p| p.is_finite());
    let outside_bounding = canvas_popup::outside_pressed(ctx, wheel_id(), layout.bounding);
    let outside_shape = !opening_frame && input.any_pressed && press_pos.is_some_and(|p| !point_inside_wheel(layout, p));
    if outside_bounding || outside_shape {
        if input.primary_pressed {
            app.ui.komaphone.quick_wheel.consumed_dismiss_press = true;
            ctx.data_mut(|d| d.insert_temp(dismiss_frame_id(), input.frame));
            close(app, ctx);
            return DismissOutcome::Closed;
        }
        if input.sec_pressed
            && let Some(p) = press_pos
        {
            open(app, ctx, [p.x, p.y], target);
            return DismissOutcome::Repositioned;
        }
        close(app, ctx);
        return DismissOutcome::Closed;
    }
    if !opening_frame && input.sec_pressed && press_pos.is_some_and(|p| point_inside_wheel(layout, p)) {
        close(app, ctx);
        return DismissOutcome::Closed;
    }
    DismissOutcome::Keep
}

fn clamp_center(screen: Rect, pos: [f32; 2]) -> [f32; 2] {
    if !screen.is_finite() || screen.width() <= 0.0 || screen.height() <= 0.0 {
        return [SIDE_CLEARANCE, TOP_CLEARANCE];
    }
    let fallback = screen.center();
    let x = if pos[0].is_finite() { pos[0] } else { fallback.x };
    let y = if pos[1].is_finite() { pos[1] } else { fallback.y };
    let min_x = screen.left() + SIDE_CLEARANCE;
    let max_x = screen.right() - SIDE_CLEARANCE;
    let min_y = screen.top() + TOP_CLEARANCE;
    let max_y = screen.bottom() - BOTTOM_CLEARANCE;
    let cx = if min_x <= max_x { x.clamp(min_x, max_x) } else { fallback.x };
    let cy = if min_y <= max_y { y.clamp(min_y, max_y) } else { fallback.y };
    [cx, cy]
}

fn wheel_layout(screen: Rect, raw_center: [f32; 2]) -> WheelLayout {
    let clamped = clamp_center(screen, raw_center);
    let center = pos2(clamped[0], clamped[1]);
    let circle = Rect::from_center_size(center, Vec2::splat(WHEEL_RADIUS * 2.0));
    let dock = Rect::from_min_size(pos2(center.x - DOCK_WIDTH * 0.5, center.y + WHEEL_RADIUS + DOCK_GAP), vec2(DOCK_WIDTH, DOCK_HEIGHT));
    let bounding = circle.union(dock);
    WheelLayout { center, circle, dock, bounding }
}

fn point_inside_wheel(layout: &WheelLayout, p: Pos2) -> bool {
    p.is_finite() && (p.distance(layout.center) <= WHEEL_RADIUS || layout.dock.contains(p))
}

fn slot_angle(index: usize) -> f32 {
    -FRAC_PI_2 + index as f32 * FRAC_PI_4
}

fn slot_center(center: Pos2, index: usize) -> Pos2 {
    let a = slot_angle(index);
    center + vec2(a.cos(), a.sin()) * SLOT_RING_R
}

fn slot_for_angle(angle_rad: f32) -> usize {
    if !angle_rad.is_finite() {
        return 0;
    }
    let sector = TAU / FAVORITE_SLOT_COUNT as f32;
    let shifted = (angle_rad + FRAC_PI_2 + sector * 0.5).rem_euclid(TAU);
    ((shifted / sector).floor() as usize) % FAVORITE_SLOT_COUNT
}

fn hit_test_slot(center: Pos2, p: Pos2) -> Option<usize> {
    if !p.is_finite() {
        return None;
    }
    (0..FAVORITE_SLOT_COUNT).find(|&i| p.distance(slot_center(center, i)) <= SLOT_RADIUS)
}

fn sv_triangle(center: Pos2, radius: f32, hue_deg: f32) -> [Pos2; 3] {
    let h = if hue_deg.is_finite() { hue_deg.rem_euclid(360.0) / 360.0 } else { 0.0 };
    let at = |turns: f32| {
        let a = (h + turns) * TAU;
        center + vec2(a.cos(), -a.sin()) * radius
    };
    [at(0.0), at(1.0 / 3.0), at(2.0 / 3.0)]
}

fn sv_to_pos([hue, white, black]: [Pos2; 3], s: f32, v: f32) -> Pos2 {
    let s = if s.is_finite() { s.clamp(0.0, 1.0) } else { 0.0 };
    let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    black + (white - black) * v + (hue - white) * (v * s)
}

fn barycentric_sv(tri: [Pos2; 3], p: Pos2) -> Option<(f32, f32)> {
    triangle_sv(tri, p)
}

fn point_in_triangle([hue, white, black]: [Pos2; 3], p: Pos2) -> bool {
    if !p.is_finite() {
        return false;
    }
    let (a, c, d) = (white - black, hue - white, p - black);
    let det = a.x * c.y - a.y * c.x;
    if !det.is_finite() || det.abs() < 1e-6 {
        return false;
    }
    let v = (d.x * c.y - d.y * c.x) / det;
    let vs = (a.x * d.y - a.y * d.x) / det;
    if !(v.is_finite() && vs.is_finite()) {
        return false;
    }
    const SLACK: f32 = 0.03;
    (1.0 - v) >= -SLACK && (v - vs) >= -SLACK && vs >= -SLACK
}

fn sanitize_rgb(rgb: [f32; 3]) -> [f32; 3] {
    rgb.map(|c| if c.is_finite() { c.clamp(0.0, 1.0) } else { 0.0 })
}

fn fg_rgb(app: &PhotocraftApp) -> [f32; 3] {
    let c = app.session.tools.foreground;
    sanitize_rgb([c[0], c[1], c[2]])
}

pub(crate) fn colors_close(a: [f32; 3], b: [f32; 3]) -> bool {
    (a[0] - b[0]).abs() <= RECENT_COLOR_EPS && (a[1] - b[1]).abs() <= RECENT_COLOR_EPS && (a[2] - b[2]).abs() <= RECENT_COLOR_EPS
}

fn sync_wheel_color(app: &mut PhotocraftApp, center: Pos2) -> WheelColor {
    let [h, s, v] = rgb_to_hsb(fg_rgb(app));
    let state = &mut app.ui.komaphone.quick_wheel;
    let val = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
    let fallback_hue = if state.cached_hue.is_finite() { state.cached_hue.rem_euclid(360.0) } else { 0.0 };
    let (hue, sat, val) = if val > 1e-3 && s > 1e-3 && h.is_finite() {
        let measured_hue = h.rem_euclid(360.0);
        let sat = s.clamp(0.0, 1.0);
        if state.active_drag == DRAG_NONE {
            state.cached_hue = measured_hue;
            state.cached_sat = sat;
            (measured_hue, sat, val)
        } else {
            (fallback_hue, sat, val)
        }
    } else if val > 1e-3 {
        (fallback_hue, 0.0, val)
    } else {
        let sat = if state.cached_sat.is_finite() { state.cached_sat.clamp(0.0, 1.0) } else { 0.0 };
        (fallback_hue, sat, 0.0)
    };
    WheelColor { hue, sat, val, tri: sv_triangle(center, TRI_RADIUS, hue) }
}

pub(crate) fn apply_foreground_color(app: &mut PhotocraftApp, ctx: &Context, target: QuickWheelTarget, rgb: [f32; 3]) {
    let rgb = sanitize_rgb(rgb);
    match target {
        QuickWheelTarget::Document => set_color(app, ctx, false, rgb),
        QuickWheelTarget::World => {
            let key = format!("quick-wheel-color:{}", color_gesture_id(ctx));
            let _ = app.run("tools.setColors", json!({ "foreground": [rgb[0], rgb[1], rgb[2], 1.0], "coalesce": key }));
            app.ui.world.tools.color = app.session.tools.foreground;
        }
    }
}

fn update_circle_interaction(
    app: &mut PhotocraftApp,
    ctx: &Context,
    input: &FrameInput,
    layout: &WheelLayout,
    target: QuickWheelTarget,
    color: &mut WheelColor,
) {
    let pointer = input.interact_pos.or(input.hover_pos).filter(|p| p.is_finite());
    let clicked_slot = begin_circle_press(&mut app.ui.komaphone.quick_wheel, input.primary_pressed, pointer, layout, color.tri);
    if (input.primary_down || input.primary_pressed)
        && let Some(p) = pointer
    {
        step_color_drag(app, ctx, layout.center, target, p, color);
    }
    if app.ui.komaphone.quick_wheel.active_drag != DRAG_NONE && !input.primary_down {
        finish_color_drag(app, ctx);
    }
    if let Some(slot) = clicked_slot {
        apply_slot(app, target, slot);
    }
    update_circle_hover(&mut app.ui.komaphone.quick_wheel, ctx, input.hover_pos, layout.center, color.tri);
}

fn begin_circle_press(state: &mut QuickWheelState, primary_pressed: bool, pointer: Option<Pos2>, layout: &WheelLayout, tri: [Pos2; 3]) -> Option<usize> {
    if !primary_pressed {
        return None;
    }
    let p = pointer.filter(|p| layout.circle.contains(*p))?;
    let dist = p.distance(layout.center);
    if (HUE_INNER_R - 2.0..=HUE_OUTER_R + 2.0).contains(&dist) {
        state.active_drag = DRAG_HUE;
        None
    } else if point_in_triangle(tri, p) {
        state.active_drag = DRAG_SV;
        None
    } else {
        hit_test_slot(layout.center, p)
    }
}

fn step_color_drag(app: &mut PhotocraftApp, ctx: &Context, center: Pos2, target: QuickWheelTarget, p: Pos2, color: &mut WheelColor) {
    let drag = app.ui.komaphone.quick_wheel.active_drag;
    let mut changed = false;
    if drag == DRAG_HUE {
        let angle = (center.y - p.y).atan2(p.x - center.x).rem_euclid(TAU);
        if angle.is_finite() {
            color.hue = (angle / TAU * 360.0).rem_euclid(360.0);
            color.tri = sv_triangle(center, TRI_RADIUS, color.hue);
            app.ui.komaphone.quick_wheel.cached_hue = color.hue;
            changed = true;
        }
    } else if drag == DRAG_SV
        && let Some((new_s, new_v)) = barycentric_sv(color.tri, p)
    {
        color.sat = new_s;
        color.val = new_v;
        if color.val > 1e-4 {
            app.ui.komaphone.quick_wheel.cached_sat = color.sat;
        }
        changed = true;
    }
    if changed {
        let rgb = sanitize_rgb(hsb_to_rgb([color.hue, color.sat, color.val]));
        let prev = fg_rgb(app);
        if (rgb[0] - prev[0]).abs() > f32::EPSILON || (rgb[1] - prev[1]).abs() > f32::EPSILON || (rgb[2] - prev[2]).abs() > f32::EPSILON {
            apply_foreground_color(app, ctx, target, rgb);
            ctx.data_mut(|d| d.insert_temp(color_dirty_id(), true));
        }
    }
}

fn finish_color_drag(app: &mut PhotocraftApp, ctx: &Context) {
    app.ui.komaphone.quick_wheel.active_drag = DRAG_NONE;
    let dirty = ctx.data_mut(|d| {
        let was = d.get_temp::<bool>(color_dirty_id()).unwrap_or(false);
        d.remove::<bool>(color_dirty_id());
        was
    });
    if dirty {
        let rgb = fg_rgb(app);
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
}

fn update_circle_hover(state: &mut QuickWheelState, ctx: &Context, hover_pos: Option<Pos2>, center: Pos2, tri: [Pos2; 3]) {
    if state.active_drag != DRAG_NONE {
        state.hovered_slot = None;
        ctx.set_cursor_icon(CursorIcon::Crosshair);
        return;
    }
    let Some(p) = hover_pos.filter(|p| p.is_finite()) else {
        state.hovered_slot = None;
        return;
    };
    state.hovered_slot = hit_test_slot(center, p);
    let dist = p.distance(center);
    if state.hovered_slot.is_some() {
        ctx.set_cursor_icon(CursorIcon::PointingHand);
    } else if (HUE_INNER_R - 2.0..=HUE_OUTER_R + 2.0).contains(&dist) || point_in_triangle(tri, p) {
        ctx.set_cursor_icon(CursorIcon::Crosshair);
    }
}

fn resolve_preset(presets: &[BrushPreset], query: &str) -> Option<String> {
    if let Some(p) = presets.iter().find(|p| !is_blender_preset(p) && p.name.eq_ignore_ascii_case(query)) {
        return Some(p.name.clone());
    }
    let needle = query.to_ascii_lowercase();
    presets.iter().find(|p| !is_blender_preset(p) && p.name.to_ascii_lowercase().contains(&needle)).map(|p| p.name.clone())
}

fn infer_icon(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("eras") {
        "eraser"
    } else if lower.contains("water") {
        "droplet"
    } else if lower.contains("oil") || lower.contains("gouache") {
        "palette"
    } else if lower.contains("pencil") {
        "pencil"
    } else if lower.contains("ink") || lower.contains("pen") || lower.contains("callig") {
        "pen-tool"
    } else if lower.contains("air") {
        "cloud"
    } else if lower.contains("chalk") || lower.contains("charcoal") || lower.contains("pastel") || lower.contains("crayon") {
        "sparkles"
    } else if lower.contains("soft") {
        "circle-dashed"
    } else {
        "brush"
    }
}

fn resolve_slot(app: &PhotocraftApp, target: QuickWheelTarget, index: usize) -> ResolvedSlot {
    let presets = &app.session.tools.presets;
    let custom = app.ui.komaphone.quick_wheel.favorites.get(index).map(|s| s.trim()).filter(|s| !s.is_empty()).filter(|name| {
        !presets.iter().any(|p| p.name.eq_ignore_ascii_case(name) && is_blender_preset(p))
            && !(name.to_ascii_lowercase().contains("blender") && resolve_preset(presets, name).is_none())
    });
    let (full_name, short_label, query, icon, kind) = if let Some(name) = custom {
        let short = name.split_whitespace().next().unwrap_or(name);
        (name.to_owned(), short.to_owned(), name, infer_icon(name), SlotKind::Custom)
    } else {
        let def = DEFAULT_SLOTS.get(index).copied().unwrap_or(DEFAULT_SLOTS[0]);
        (def.name.to_owned(), def.short.to_owned(), def.query, def.icon, def.kind)
    };
    let preset_name = resolve_preset(presets, query);
    let active = is_slot_active(app, target, kind, preset_name.as_deref(), query);
    ResolvedSlot { full_name, short_label, icon, preset_name, kind, active }
}

fn is_slot_active(app: &PhotocraftApp, target: QuickWheelTarget, kind: SlotKind, preset_name: Option<&str>, query: &str) -> bool {
    let current = app.session.tools.current_preset.as_deref();
    let matches_preset = || match preset_name {
        Some(name) => current.is_some_and(|c| c.eq_ignore_ascii_case(name)),
        None => current.is_some_and(|c| c.eq_ignore_ascii_case(query)),
    };
    match kind {
        SlotKind::Eraser => match target {
            QuickWheelTarget::Document => app.ui.tool == Tool::Eraser,
            QuickWheelTarget::World => app.ui.world.tool == WorldTool::Eraser,
        },
        SlotKind::Pencil => match target {
            QuickWheelTarget::Document => app.ui.tool == Tool::Pencil,
            QuickWheelTarget::World => app.ui.world.tool == WorldTool::Pencil,
        },
        _ => match target {
            QuickWheelTarget::Document => app.ui.tool == Tool::Brush && app.session.tools.brush.smudge.is_none() && matches_preset(),
            QuickWheelTarget::World => app.ui.world.tool == WorldTool::Brush && matches_preset(),
        },
    }
}

fn apply_slot(app: &mut PhotocraftApp, target: QuickWheelTarget, index: usize) {
    if target == QuickWheelTarget::World && app.ui.world.unfinished() {
        return;
    }
    let slot = resolve_slot(app, target, index);
    match target {
        QuickWheelTarget::Document => {
            let doc_tool = match slot.kind {
                SlotKind::Eraser => Tool::Eraser,
                SlotKind::Pencil => Tool::Pencil,
                _ => Tool::Brush,
            };
            tool_memory::select(app, doc_tool);
            paint_mouse::sync_tool_brush(app);
        }
        QuickWheelTarget::World => {
            let world_tool = match slot.kind {
                SlotKind::Eraser => WorldTool::Eraser,
                SlotKind::Pencil => WorldTool::Pencil,
                _ => WorldTool::Brush,
            };
            select_world_tool_kind(app, world_tool);
        }
    }

    let applied_preset = slot.preset_name.as_deref().is_some_and(|name| crate::komaphone_presets::select_preset(app, name, false));
    if !applied_preset {
        apply_slot_fallback(app, slot.kind);
    }
    crate::komaphone_workspace::sanitize_komaphone_brush(app);

    if target == QuickWheelTarget::World {
        app.ui.world.message = None;
        refresh_locked_width_from_brush(app);
        app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(MAX_BRUSH_SIZE));
    }
}

fn apply_slot_fallback(app: &mut PhotocraftApp, kind: SlotKind) {
    let before = app.session.tools.brush.clone();
    let mut after = before.clone();
    match kind {
        SlotKind::HardRound => {
            after.size = 24.0;
            after.hardness = 1.0;
            after.opacity = 1.0;
            after.flow = 1.0;
            after.smudge = None;
        }
        SlotKind::SoftRound => {
            after.size = 45.0;
            after.hardness = 0.0;
            after.opacity = 1.0;
            after.flow = 0.8;
            after.smudge = None;
        }
        SlotKind::Pencil => {
            after.size = 4.0;
            after.hardness = 1.0;
            after.opacity = 1.0;
            after.smudge = None;
        }
        SlotKind::Ink => {
            after.size = 8.0;
            after.hardness = 1.0;
            after.opacity = 1.0;
            after.flow = 1.0;
            after.spacing = 0.05;
            after.smudge = None;
        }
        SlotKind::Chalk => {
            after.size = 36.0;
            after.hardness = 0.65;
            after.opacity = 0.85;
            after.flow = 0.85;
            after.smudge = None;
        }
        SlotKind::Airbrush => {
            after.size = 72.0;
            after.hardness = 0.0;
            after.opacity = 0.65;
            after.flow = 0.15;
            after.smudge = None;
        }
        SlotKind::Watercolor => {
            after.size = 110.0;
            after.hardness = 0.0;
            after.opacity = 1.0;
            after.flow = 0.35;
            after.wet_edges = true;
            after.smudge = None;
        }
        SlotKind::Eraser | SlotKind::Custom => return,
    }
    brush_panel::commit(app, &before, &after);
}

fn paint_wheel_body(ui: &Ui, screen: Rect, layout: &WheelLayout, tokens: &Tokens, color: &WheelColor) {
    let shadow_painter = ui.painter().with_clip_rect(screen);
    for (expand, dy, alpha) in [(8.0, 6.0, 0.14), (4.5, 4.0, 0.22), (2.0, 2.0, 0.32)] {
        shadow_painter.circle_filled(layout.center + vec2(0.0, dy), WHEEL_RADIUS + expand, tokens.shadow.gamma_multiply(alpha));
    }

    let painter = ui.painter();
    painter.circle_filled(layout.center, WHEEL_RADIUS, tokens.card);
    painter.circle_stroke(layout.center, WHEEL_RADIUS, Stroke::new(1.0, tokens.card_border));
    painter.circle_stroke(layout.center, SEP_RING_R, Stroke::new(1.0, tokens.separator));
    painter.circle_filled(layout.center, HUE_INNER_R, tokens.field);

    painter.add(hue_ring_mesh(layout.center, HUE_INNER_R, HUE_OUTER_R));
    painter.circle_stroke(layout.center, HUE_OUTER_R, Stroke::new(1.0, tokens.card_border));
    painter.circle_stroke(layout.center, HUE_INNER_R, Stroke::new(1.0, tokens.card_border));

    let tri = color.tri;
    let mut tri_mesh = Mesh::default();
    tri_mesh.colored_vertex(tri[0], rgb32(hsb_to_rgb([color.hue, 1.0, 1.0])));
    tri_mesh.colored_vertex(tri[1], Color32::WHITE);
    tri_mesh.colored_vertex(tri[2], Color32::BLACK);
    tri_mesh.add_triangle(0, 1, 2);
    painter.add(tri_mesh);

    let tri_stroke = Stroke::new(1.0, tokens.card_border);
    painter.line_segment([tri[0], tri[1]], tri_stroke);
    painter.line_segment([tri[1], tri[2]], tri_stroke);
    painter.line_segment([tri[2], tri[0]], tri_stroke);

    let hue_rad = color.hue.to_radians();
    let ring_mid = (HUE_INNER_R + HUE_OUTER_R) * 0.5;
    let ring_knob = layout.center + vec2(hue_rad.cos(), -hue_rad.sin()) * ring_mid;
    let sv_knob = sv_to_pos(tri, color.sat, color.val);
    for (knob, inner_r, outer_r) in [(ring_knob, 5.0, 6.5), (sv_knob, 4.5, 6.0)] {
        painter.circle_stroke(knob, inner_r, Stroke::new(1.5, Color32::WHITE));
        painter.circle_stroke(knob, outer_r, Stroke::new(1.0, Color32::from_black_alpha(160)));
    }
}

fn hue_ring_mesh(center: Pos2, inner: f32, outer: f32) -> Mesh {
    let mut mesh = Mesh::default();
    for k in 0..=HUE_SEGMENTS {
        let f = k as f32 / HUE_SEGMENTS as f32;
        let a = f * TAU;
        let color = rgb32(hsb_to_rgb([f * 360.0, 1.0, 1.0]));
        let dir = vec2(a.cos(), -a.sin());
        mesh.colored_vertex(center + dir * inner, color);
        mesh.colored_vertex(center + dir * outer, color);
    }
    for k in 0..HUE_SEGMENTS {
        let base = k * 2;
        mesh.add_triangle(base, base + 1, base + 3);
        mesh.add_triangle(base, base + 3, base + 2);
    }
    mesh
}

fn paint_flick_indicator(painter: &egui::Painter, center: Pos2, slot_index: usize, tokens: &Tokens) {
    let a = slot_angle(slot_index);
    let dir = vec2(a.cos(), a.sin());
    let start = center + dir * (HUE_OUTER_R + 2.0);
    let end = center + dir * (SLOT_RING_R - SLOT_RADIUS - 3.0);
    painter.line_segment([start, end], Stroke::new(1.5, tokens.primary_bg));
}

fn paint_slots(ui: &Ui, screen: Rect, center: Pos2, slots: &[ResolvedSlot; FAVORITE_SLOT_COUNT], hovered_slot: Option<usize>, tokens: &Tokens) {
    let painter = ui.painter();
    for (i, slot) in slots.iter().enumerate() {
        let sc = slot_center(center, i);
        let slot_rect = Rect::from_center_size(sc, Vec2::splat(SLOT_RADIUS * 2.0));
        remember_rect(ui.ctx(), screen, &format!("quickWheel.slot.{i}"), slot_rect);

        let hovered = hovered_slot == Some(i);
        let (fill, stroke, icon_tint, text_color) = if slot.active {
            let active_fg = tokens.accent_soft_text_pair(tokens.card).0;
            (tokens.accent_soft, Stroke::new(1.5, tokens.accent), active_fg, active_fg)
        } else if hovered {
            (tokens.hover, Stroke::new(1.5, tokens.primary_bg), tokens.text, tokens.text)
        } else {
            (tokens.field, Stroke::new(1.0, tokens.card_border), tokens.icon, tokens.text_dim)
        };

        painter.circle_filled(sc, SLOT_RADIUS, fill);
        painter.circle_stroke(sc, SLOT_RADIUS, stroke);

        let icon_rect = Rect::from_center_size(sc - vec2(0.0, 5.5), vec2(18.0, 18.0));
        icons::paint(ui, icon_rect, slot.icon, 15.5, icon_tint);

        let mut job = LayoutJob::simple_singleline(slot.short_label.clone(), FontId::proportional(9.5), text_color);
        job.wrap = TextWrapping::truncate_at_width(38.0);
        let galley = painter.layout_job(job);
        let text_pos = pos2(sc.x - galley.size().x * 0.5, sc.y + 11.0 - galley.size().y * 0.5);
        painter.galley(text_pos, galley, text_color);
    }
}

fn paint_slot_tooltip(ui: &Ui, screen: Rect, layout: &WheelLayout, tokens: &Tokens, label: &str, accented: bool) {
    let painter = ui.painter().with_clip_rect(screen);
    let mut job = LayoutJob::simple_singleline(label.to_owned(), FontId::proportional(11.0), tokens.text);
    job.wrap = TextWrapping::truncate_at_width(216.0);
    let galley = painter.layout_job(job);
    let pill_w = (galley.size().x + 14.0).clamp(44.0, 230.0);
    let pill_center = pos2(layout.center.x, layout.center.y + WHEEL_RADIUS + DOCK_GAP * 0.5 - 2.0);
    let pill = Rect::from_center_size(pill_center, vec2(pill_w, 18.0));
    let border = if accented { tokens.primary_bg } else { tokens.card_border };
    painter.rect_filled(pill.translate(vec2(0.0, 1.5)), CornerRadius::same(4), tokens.shadow.gamma_multiply(0.35));
    painter.rect_filled(pill, CornerRadius::same(4), tokens.card);
    painter.rect_stroke(pill, CornerRadius::same(4), Stroke::new(1.0, border), StrokeKind::Inside);
    painter.galley(pill.center() - galley.size() * 0.5, galley, tokens.text);
}

/// Renders the flat matte dock below the circle. Returns `true` when `All Brushes...` is clicked.
fn paint_dock(app: &mut PhotocraftApp, ui: &mut Ui, screen: Rect, layout: &WheelLayout, tokens: &Tokens) -> bool {
    let rmb_held = app.ui.komaphone.quick_wheel.rmb_held;
    let mut dock_ui = ui.new_child(UiBuilder::new().max_rect(layout.dock).layout(Layout::top_down(Align::Center)));
    dock_ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
    let frame = Frame::NONE
        .fill(tokens.card)
        .stroke(Stroke::new(1.0, tokens.card_border))
        .corner_radius(CornerRadius::same(4))
        .shadow(Shadow { offset: [0, 6], blur: 16, spread: 0, color: tokens.shadow })
        .inner_margin(Margin { left: DOCK_PAD_X, right: DOCK_PAD_X, top: DOCK_PAD_TOP, bottom: DOCK_PAD_BOTTOM });

    let inner_w = DOCK_WIDTH - f32::from(DOCK_PAD_X) * 2.0;
    frame
        .show(&mut dock_ui, |ui| {
            ui.set_width(inner_w);
            paint_recent_colors(app, ui, screen, inner_w, tokens);

            let (sep_rect, _) = ui.allocate_exact_size(vec2(inner_w, HAIRLINE_ROW_H), Sense::hover());
            ui.painter().hline(sep_rect.x_range(), sep_rect.center().y, Stroke::new(1.0, tokens.separator));

            paint_brush_sliders(app, ui, screen, inner_w, tokens);

            ui.add_space(BUTTON_TOP_GAP);
            paint_all_brushes_button(ui, screen, inner_w, tokens, rmb_held)
        })
        .inner
}

fn paint_recent_colors(app: &mut PhotocraftApp, ui: &mut Ui, screen: Rect, inner_w: f32, tokens: &Tokens) {
    let target = app.ui.komaphone.quick_wheel.target;
    let rmb_held = app.ui.komaphone.quick_wheel.rmb_held;
    let recents: [Option<[f32; 3]>; QUICK_WHEEL_RECENT_SLOTS] = array::from_fn(|i| app.ui.komaphone.quick_wheel.recent_colors.get(i).copied());
    let current_fg = fg_rgb(app);
    let (row_rect, _) = ui.allocate_exact_size(vec2(inner_w, RECENT_ROW_H), Sense::hover());
    let total_w = QUICK_WHEEL_RECENT_SLOTS as f32 * (RECENT_DOT_RADIUS * 2.0) + (QUICK_WHEEL_RECENT_SLOTS - 1) as f32 * RECENT_DOT_GAP;
    let start_x = row_rect.center().x - total_w * 0.5 + RECENT_DOT_RADIUS;
    let cy = row_rect.center().y;

    let mut picked = None;
    for (i, swatch) in recents.into_iter().enumerate() {
        let center = pos2(start_x + i as f32 * (RECENT_DOT_RADIUS * 2.0 + RECENT_DOT_GAP), cy);
        let dot_rect = Rect::from_center_size(center, Vec2::splat(RECENT_DOT_RADIUS * 2.0));
        remember_rect(ui.ctx(), screen, &format!("quickWheel.recent.{i}"), dot_rect);

        if let Some(rgb) = swatch {
            let color = rgb32(rgb);
            let resp = ui.interact(dot_rect, ui.scope_id().with(("qw-recent", i)), Sense::click());
            resp.widget_info(|| WidgetInfo::labeled(Role::Button, !rmb_held, format!("Recent color {}", i + 1)));
            let is_current = colors_close(rgb, current_fg);
            let stroke = if is_current {
                Stroke::new(1.5, tokens.accent)
            } else if resp.hovered() && !rmb_held {
                Stroke::new(1.5, tokens.primary_bg)
            } else {
                Stroke::new(1.0, tokens.card_border)
            };
            ui.painter().circle_filled(center, RECENT_DOT_RADIUS, color);
            ui.painter().circle_stroke(center, RECENT_DOT_RADIUS, stroke);
            if resp.hovered() && !rmb_held {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() && !rmb_held {
                picked = Some(rgb);
            }
        } else {
            ui.painter().circle_filled(center, RECENT_DOT_RADIUS - 0.5, tokens.field);
            ui.painter().circle_stroke(center, RECENT_DOT_RADIUS - 0.5, Stroke::new(1.0, tokens.separator));
        }
    }

    if let Some(rgb) = picked {
        let ctx = ui.ctx().clone();
        apply_foreground_color(app, &ctx, target, rgb);
        record_recent_color(&mut app.ui.komaphone.quick_wheel, rgb);
    }
}

fn curved_fraction(value: f32, lo: f32, hi: f32, curve: f32) -> f32 {
    if !(value.is_finite() && lo.is_finite() && hi.is_finite() && hi > lo && curve.is_finite() && curve > 0.0) {
        return 0.0;
    }
    ((value - lo) / (hi - lo)).clamp(0.0, 1.0).powf(1.0 / curve)
}

fn curved_value(frac: f32, lo: f32, hi: f32, curve: f32) -> f32 {
    if !(lo.is_finite() && hi.is_finite() && hi > lo) {
        return lo;
    }
    let f = if frac.is_finite() { frac.clamp(0.0, 1.0) } else { 0.0 };
    if curve.is_finite() && curve > 0.0 { (lo + f.powf(curve) * (hi - lo)).clamp(lo, hi) } else { (lo + f * (hi - lo)).clamp(lo, hi) }
}

fn paint_brush_sliders(app: &mut PhotocraftApp, ui: &mut Ui, screen: Rect, inner_w: f32, tokens: &Tokens) {
    let target = app.ui.komaphone.quick_wheel.target;
    let rmb_held = app.ui.komaphone.quick_wheel.rmb_held;
    if target == QuickWheelTarget::Document {
        paint_mouse::sync_tool_brush(app);
    }
    let can_edit = !rmb_held && (target != QuickWheelTarget::World || !app.ui.world.unfinished());
    let before = app.session.tools.brush.clone();
    let mut brush = before.clone();

    ui.add_enabled_ui(can_edit, |ui| {
        ui.spacing_mut().item_spacing = vec2(4.0, 0.0);

        let mut size_frac = curved_fraction(brush.size.clamp(SLIDER_SIZE_MIN, SLIDER_SIZE_MAX), SLIDER_SIZE_MIN, SLIDER_SIZE_MAX, SLIDER_SIZE_CURVE);
        let size_text = format!("{:.0} px", brush.size.max(SLIDER_SIZE_MIN));
        let size_resp = slider_line_row(ui, inner_w, "Size", &mut size_frac, &size_text, tokens);
        size_resp.widget_info(|| WidgetInfo::slider(can_edit, f64::from(brush.size), "Brush size"));
        remember_rect(ui.ctx(), screen, "quickWheel.size", size_resp.rect);
        if widgets::second_click(ui, &size_resp) {
            brush.size = SLIDER_SIZE_RESET;
        } else if size_resp.changed() {
            brush.size = curved_value(size_frac, SLIDER_SIZE_MIN, SLIDER_SIZE_MAX, SLIDER_SIZE_CURVE).round().clamp(SLIDER_SIZE_MIN, SLIDER_SIZE_MAX);
        }

        ui.add_space(SLIDER_ROW_GAP);

        let mut opacity = if brush.opacity.is_finite() { brush.opacity.clamp(0.0, 1.0) } else { SLIDER_OPACITY_RESET };
        let opac_text = format!("{:.0}%", (opacity * 100.0).round());
        let opac_resp = slider_line_row(ui, inner_w, "Opac", &mut opacity, &opac_text, tokens);
        opac_resp.widget_info(|| WidgetInfo::slider(can_edit, f64::from(opacity * 100.0), "Brush opacity"));
        remember_rect(ui.ctx(), screen, "quickWheel.opacity", opac_resp.rect);
        if widgets::second_click(ui, &opac_resp) {
            brush.opacity = SLIDER_OPACITY_RESET;
        } else if opac_resp.changed() {
            brush.opacity = ((opacity * 100.0).round() / 100.0).clamp(0.0, 1.0);
        }
    });

    if can_edit {
        let changed = before != brush;
        if target == QuickWheelTarget::World && changed {
            app.ui.world.message = None;
        }
        brush_panel::commit_gesture(app, ui.ctx(), &before, &brush);
        if target == QuickWheelTarget::World && changed {
            refresh_locked_width_from_brush(app);
            app.ui.world.tools.brush_width = f64::from(app.session.tools.brush.size).clamp(1.0, f64::from(MAX_BRUSH_SIZE));
        }
    }
}

fn slider_line_row(ui: &mut Ui, inner_w: f32, label: &str, value: &mut f32, readout: &str, tokens: &Tokens) -> egui::Response {
    ui.allocate_ui_with_layout(vec2(inner_w, SLIDER_ROW_H), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let (label_rect, _) = ui.allocate_exact_size(vec2(LABEL_COL_W, SLIDER_ROW_H), Sense::hover());
        ui.painter().text(label_rect.left_center(), Align2::LEFT_CENTER, label, FontId::proportional(11.0), tokens.text_dim);
        let resp = ui
            .allocate_ui_with_layout(vec2(SLIDER_COL_W, SLIDER_ROW_H), Layout::left_to_right(Align::Center), |ui| {
                widgets::slider(ui, value, 0.0..=1.0, None).accessible_name(label)
            })
            .inner;
        let (val_rect, _) = ui.allocate_exact_size(vec2(READOUT_COL_W, SLIDER_ROW_H), Sense::hover());
        ui.painter().text(val_rect.right_center(), Align2::RIGHT_CENTER, readout, FontId::monospace(10.5), tokens.text);
        resp
    })
    .inner
}

fn paint_all_brushes_button(ui: &mut Ui, screen: Rect, inner_w: f32, tokens: &Tokens, rmb_held: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(inner_w, ALL_BRUSHES_H), Sense::click());
    remember_rect(ui.ctx(), screen, "quickWheel.allBrushes", rect);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, !rmb_held, "All Brushes..."));
    let fill = if resp.is_pointer_button_down_on() && !rmb_held {
        tokens.pressed
    } else if resp.hovered() && !rmb_held {
        tokens.hover
    } else {
        tokens.field
    };
    let border = if resp.hovered() && !rmb_held { tokens.field_border } else { tokens.card_border };
    ui.painter().rect_filled(rect, CornerRadius::same(3), fill);
    ui.painter().rect_stroke(rect, CornerRadius::same(3), Stroke::new(1.0, border), StrokeKind::Inside);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, "All Brushes...", FontId::proportional(11.0), tokens.text);
    if resp.hovered() && !rmb_held {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked() && !rmb_held
}

#[cfg(test)]
mod tests {
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, FRAC_PI_8, PI};

    use egui::{Rect, pos2};

    use super::{
        DEFAULT_SLOTS, FAVORITE_SLOT_COUNT, QuickWheelState, RECENT_COLOR_LIMIT, TRI_RADIUS, WHEEL_RADIUS, barycentric_sv, clamp_center, record_recent_color,
        slot_angle, slot_for_angle, sv_to_pos, sv_triangle, wheel_layout,
    };

    #[test]
    fn clamp_center_keeps_circle_and_dock_inside_viewports() {
        for (w, h) in [(1280.0, 720.0), (1600.0, 900.0)] {
            let screen = Rect::from_min_max(pos2(0.0, 0.0), pos2(w, h));
            for raw in [[-500.0, -500.0], [0.0, 0.0], [w, 0.0], [0.0, h], [w, h], [w + 500.0, h + 500.0], [f32::NAN, f32::INFINITY]] {
                let layout = wheel_layout(screen, raw);
                assert!(layout.circle.left() >= screen.left() + 7.9, "{w}x{h} raw={raw:?} circle={:?}", layout.circle);
                assert!(layout.circle.right() <= screen.right() - 7.9, "{w}x{h} raw={raw:?} circle={:?}", layout.circle);
                assert!(layout.circle.top() >= screen.top() + 7.9, "{w}x{h} raw={raw:?} circle={:?}", layout.circle);
                assert!(layout.dock.bottom() <= screen.bottom() - 7.9, "{w}x{h} raw={raw:?} dock={:?}", layout.dock);
                assert!(layout.center.y <= screen.bottom() - (WHEEL_RADIUS + 78.0));
                assert!(layout.bounding.is_finite());
            }
        }

        let tiny = Rect::from_min_max(pos2(0.0, 0.0), pos2(200.0, 200.0));
        let clamped = clamp_center(tiny, [10.0, 190.0]);
        assert!((clamped[0] - 100.0).abs() < 1e-4);
        assert!((clamped[1] - 100.0).abs() < 1e-4);
    }

    #[test]
    fn slot_for_angle_covers_all_eight_sectors_and_wraps() {
        for i in 0..FAVORITE_SLOT_COUNT {
            let center = slot_angle(i);
            assert_eq!(slot_for_angle(center), i, "center of slot {i}");
            assert_eq!(slot_for_angle(center - FRAC_PI_8 + 0.02), i, "left edge of slot {i}");
            assert_eq!(slot_for_angle(center + FRAC_PI_8 - 0.02), i, "right edge of slot {i}");
        }
        assert_eq!(slot_for_angle(-FRAC_PI_2), 0);
        assert_eq!(slot_for_angle(0.0), 2);
        assert_eq!(slot_for_angle(FRAC_PI_2), 4);
        assert_eq!(slot_for_angle(PI), 6);
        assert_eq!(slot_for_angle(-PI), 6);
        assert_eq!(slot_for_angle(PI - 0.02), 6);
        assert_eq!(slot_for_angle(-PI + 0.02), 6);
        assert_eq!(slot_for_angle(-FRAC_PI_2 - FRAC_PI_4), 7);
        assert_eq!(slot_for_angle(f32::NAN), 0);
        assert_eq!(slot_for_angle(f32::INFINITY), 0);
    }

    #[test]
    fn record_recent_color_deduplicates_promotes_and_caps() {
        let mut state = QuickWheelState::default();
        assert_eq!(RECENT_COLOR_LIMIT, 20);
        // 24 distinct RGB entries spaced well beyond RECENT_COLOR_EPS (0.015).
        let palette: Vec<[f32; 3]> = (0..24)
            .map(|i| {
                let r = ((i % 4) as f32) * 0.3;
                let g = (((i / 4) % 3) as f32) * 0.4;
                let b = ((i / 12) as f32) * 0.8;
                [r, g, b]
            })
            .collect();
        for &color in &palette {
            record_recent_color(&mut state, color);
        }
        assert_eq!(state.recent_colors.len(), RECENT_COLOR_LIMIT);
        assert_eq!(state.recent_colors[0], palette[23]);
        assert!(!state.recent_colors.contains(&palette[0]));
        assert!(!state.recent_colors.contains(&palette[3]));

        // Nearly identical entry to palette[4] deduplicates and moves to the front.
        let near = [palette[4][0] + 0.005, palette[4][1] - 0.005, palette[4][2] + 0.005];
        record_recent_color(&mut state, near);
        assert_eq!(state.recent_colors.len(), RECENT_COLOR_LIMIT);
        assert_eq!(state.recent_colors[0], near);
        assert_eq!(state.recent_colors[1], palette[23]);

        // Non-finite inputs are ignored.
        record_recent_color(&mut state, [f32::NAN, 0.2, 0.3]);
        assert_eq!(state.recent_colors.len(), RECENT_COLOR_LIMIT);
        assert_eq!(state.recent_colors[0], near);

        super::clear_recent_colors(&mut state);
        assert!(state.recent_colors.is_empty());
    }

    #[test]
    fn barycentric_sv_round_trips_corners_and_interior() {
        let center = pos2(320.0, 240.0);
        for hue in [0.0, 60.0, 137.0, 240.0, 315.0] {
            let tri = sv_triangle(center, TRI_RADIUS, hue);

            let (hs, hv) = barycentric_sv(tri, tri[0]).expect("pure hue corner");
            assert!((hs - 1.0).abs() < 1e-4 && (hv - 1.0).abs() < 1e-4, "hue={hue} -> ({hs}, {hv})");

            let (ws, wv) = barycentric_sv(tri, tri[1]).expect("white corner");
            assert!(ws.abs() < 1e-4 && (wv - 1.0).abs() < 1e-4, "hue={hue} -> ({ws}, {wv})");

            let (bs, bv) = barycentric_sv(tri, tri[2]).expect("black corner");
            assert!(bs.is_finite() && bv.abs() < 1e-4, "hue={hue} -> ({bs}, {bv})");

            for s in [0.1, 0.25, 0.5, 0.75, 0.95] {
                for v in [0.1, 0.3, 0.6, 0.85, 1.0] {
                    let p = sv_to_pos(tri, s, v);
                    assert!(p.is_finite());
                    let (s2, v2) = barycentric_sv(tri, p).expect("interior point");
                    assert!((s2 - s).abs() < 1e-3 && (v2 - v).abs() < 1e-3, "hue={hue} ({s},{v}) -> ({s2},{v2})");
                }
            }

            let (cs, cv) = barycentric_sv(tri, pos2(center.x + 500.0, center.y - 400.0)).expect("clamped outside");
            assert!(cs.is_finite() && (0.0..=1.0).contains(&cs));
            assert!(cv.is_finite() && (0.0..=1.0).contains(&cv));
        }

        let tri = sv_triangle(center, TRI_RADIUS, 45.0);
        assert!(barycentric_sv(tri, pos2(f32::NAN, 0.0)).is_none());
        assert!(barycentric_sv([center, center, center], center).is_none());
    }

    #[test]
    fn default_slot_icons_exist_and_state_serde_skips_transient_fields() {
        for slot in DEFAULT_SLOTS {
            assert!(crate::icons::exists(slot.icon), "missing icon: {}", slot.icon);
        }
        let mut state = QuickWheelState { open: true, rmb_held: true, flicked: true, consumed_dismiss_press: true, ..QuickWheelState::default() };
        state.recent_colors.push([0.2, 0.4, 0.8]);
        state.favorites.push("Ink Pen".to_owned());
        let json = serde_json::to_string(&state).expect("serialize");
        let back: QuickWheelState = serde_json::from_str(&json).expect("deserialize");
        assert!(!back.open && !back.rmb_held && !back.flicked && !back.consumed_dismiss_press);
        assert_eq!(back.recent_colors, vec![[0.2, 0.4, 0.8]]);
        assert_eq!(back.favorites, vec!["Ink Pen".to_owned()]);
    }

    #[test]
    fn quick_wheel_excludes_blenders_and_replaces_saved_blender_favorite() {
        let mut app = crate::PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        app.ui.komaphone.enabled = true;
        for (i, def) in DEFAULT_SLOTS.iter().enumerate() {
            assert!(!def.name.to_ascii_lowercase().contains("blend"), "slot {i} must not be a blender: {}", def.name);
            let resolved = super::resolve_slot(&app, super::QuickWheelTarget::Document, i);
            if let Some(name) = resolved.preset_name.as_deref() {
                let preset = app.session.tools.presets.iter().find(|p| p.name.eq_ignore_ascii_case(name)).expect("preset exists");
                assert!(!crate::komaphone_workspace::is_blender_preset(preset), "slot {i} resolved to blender preset {name}");
            }
        }
        let slot6 = super::resolve_slot(&app, super::QuickWheelTarget::Document, 6);
        assert_eq!(slot6.short_label, "Water");
        assert_eq!(slot6.preset_name.as_deref(), Some("Watercolor Wash"));

        // Saved custom favorite pointing at a Blender preset falls back to slot 6's default and selects Brush.
        app.ui.komaphone.quick_wheel.favorites = vec![String::new(); FAVORITE_SLOT_COUNT];
        app.ui.komaphone.quick_wheel.favorites[6] = "Blender Basic".into();
        let fallback = super::resolve_slot(&app, super::QuickWheelTarget::World, 6);
        assert_eq!(fallback.preset_name.as_deref(), Some("Watercolor Wash"));
        super::apply_slot(&mut app, super::QuickWheelTarget::Document, 6);
        assert_eq!(app.ui.tool, crate::Tool::Brush);
        assert!(app.session.tools.brush.smudge.is_none());
    }
}
