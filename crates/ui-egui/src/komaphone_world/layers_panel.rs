//! Compact 8-layer stack panel for Shared Canvases.
//!
//! All durable layer edits (`updateLayer`, `reorderLayers`) and viewer preferences
//! (`setActiveLayer`, `setLayerHidden`) go through the engine command seam.
use super::{PhotocraftApp, Tokens, json, remember, reviewing, run};
use crate::icons;
use crate::komaphone_workspace::{forget_rect, forget_rects as forget_control_rects};
use crate::theme::{composite_over, contrast_ratio, mix_color};
use egui::{Align, CornerRadius, CursorIcon, FontId, Layout, Rect, RichText, Sense, Stroke, StrokeKind, UiBuilder, pos2, vec2};
use photocraft_engine::scene::shared::{LAYER_COUNT, LayerBlendMode, WorldLayer};

const BLEND_MODE_GROUPS: [&[LayerBlendMode]; 6] = [
    &[LayerBlendMode::Normal],
    &[LayerBlendMode::Darken, LayerBlendMode::Multiply, LayerBlendMode::ColorBurn],
    &[LayerBlendMode::Lighten, LayerBlendMode::Screen, LayerBlendMode::ColorDodge],
    &[LayerBlendMode::Overlay, LayerBlendMode::SoftLight, LayerBlendMode::HardLight],
    &[LayerBlendMode::Difference, LayerBlendMode::Exclusion],
    &[LayerBlendMode::Hue, LayerBlendMode::Saturation, LayerBlendMode::Color, LayerBlendMode::Luminosity],
];

const MAX_LAYER_NAME_BYTES: usize = 96;
const LAYER_ROW_HEIGHT: f32 = 25.0;
const ICON_BUTTON_SIDE: f32 = 24.0;
const CHIP_RADIUS: u8 = 3;
/// Fixed vertical height reserved below the 8-layer stack for the locked/hidden notice so toggling
/// visibility or lock never shifts controls beneath the stack (`EW-28`).
const NOTICE_SLOT_HEIGHT: f32 = 20.0;
/// Post-release debounce window (seconds) before committing shared layer opacity or coalesced
/// layer-order edits, preventing rapid drags/clicks from spamming revisions (`SK-D12` `#15A`).
pub(super) const LAYER_COMMIT_DEBOUNCE_SECS: f64 = 0.30;

const STATIC_CONTROL_IDS: [&str; 7] = [
    "world.section.layers",
    "world.layer.blendMode",
    "world.layer.lockAlpha",
    "world.layer.opacity",
    "world.layer.rename",
    "world.layer.rename.input",
    "world.hiddenLayersBadge",
];

pub(super) fn forget_rects(ctx: &egui::Context) {
    forget_control_rects(ctx, STATIC_CONTROL_IDS);
    for layer_id in 0..LAYER_COUNT {
        for suffix in ["eye", "lock", "up", "down", "select"] {
            forget_rect(ctx, &format!("world.layer.{layer_id}.{suffix}"));
        }
    }
}

/// Immediately commit any pending debounced shared layer opacity or reorder edits while `active`
/// still matches their originating canvas (used before closing Shared Canvases or opening/creating
/// another canvas so edits already shown in the UI are never silently dropped).
pub(super) fn flush_pending_layer_edits_now(app: &mut PhotocraftApp) {
    let active_canvas = app.session.worlds.active.as_ref().map(|a| a.info.canvas);
    let can_dispatch = !app.ui.world.unfinished() && !reviewing(app);
    if let Some((canvas, layer, opacity, _)) = app.ui.world.pending_layer_opacity.take()
        && active_canvas == Some(canvas)
        && can_dispatch
    {
        run(app, "komaphone.world.updateLayer", json!({ "layer": layer, "opacity": opacity }));
    }
    if let Some((canvas, order, _)) = app.ui.world.pending_layer_order.take()
        && active_canvas == Some(canvas)
        && can_dispatch
    {
        run(app, "komaphone.world.reorderLayers", json!({ "order": order }));
    }
}

/// Commit any pending debounced shared layer opacity or reorder edit once its deadline elapses.
/// Called from `komaphone_world::sync` so edits still flush if the user switches dock tabs.
pub(super) fn flush_due_layer_edits(app: &mut PhotocraftApp, ctx: &egui::Context, now: f64) {
    let active_canvas = app.session.worlds.active.as_ref().map(|a| a.info.canvas);
    let can_dispatch = !app.ui.world.unfinished() && !reviewing(app);

    if let Some((canvas, layer, opacity, due)) = app.ui.world.pending_layer_opacity {
        if active_canvas != Some(canvas) || app.ui.world.layer_opacity_drag.is_some_and(|(dl, _)| dl == layer) {
            app.ui.world.pending_layer_opacity = None;
        } else if now >= due && can_dispatch {
            app.ui.world.pending_layer_opacity = None;
            run(app, "komaphone.world.updateLayer", json!({ "layer": layer, "opacity": opacity }));
        } else {
            let wait = (due - now).clamp(0.016, LAYER_COMMIT_DEBOUNCE_SECS);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
    }

    if let Some((canvas, order, due)) = app.ui.world.pending_layer_order {
        if active_canvas != Some(canvas) {
            app.ui.world.pending_layer_order = None;
        } else if now >= due && can_dispatch {
            app.ui.world.pending_layer_order = None;
            run(app, "komaphone.world.reorderLayers", json!({ "order": order }));
        } else {
            let wait = (due - now).clamp(0.016, LAYER_COMMIT_DEBOUNCE_SECS);
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(wait));
        }
    }
}

pub(super) fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let tokens = Tokens::get(ui.ctx());
    let Some((canvas, active_layer, hidden_mask, layers, layer_order)) =
        app.session.worlds.active.as_ref().map(|active| {
            (active.info.canvas, active.viewer.active_layer, active.viewer.hidden_layers, active.display.layers.clone(), active.display.layer_order)
        })
    else {
        forget_rects(ui.ctx());
        ui.add(egui::Label::new(RichText::new("Open or create a canvas to edit layers.").size(11.5).color(tokens.text_dim)).wrap().selectable(false));
        return;
    };

    let display_order = app.ui.world.pending_layer_order.filter(|(c, _, _)| *c == canvas).map_or(layer_order, |(_, o, _)| o);

    if app.ui.world.layer_opacity_drag.is_some_and(|(l, _)| l != active_layer) {
        app.ui.world.layer_opacity_drag = None;
    }
    if app.ui.world.renaming_layer.is_none() {
        forget_rect(ui.ctx(), "world.layer.rename.input");
    }

    let can_edit = idle && !reviewing(app);
    let can_dispatch = !app.ui.world.unfinished() && !reviewing(app);

    ui.spacing_mut().item_spacing.y = 3.0;
    let hdr =
        ui.add(egui::Label::new(RichText::new(format!("Layers ({LAYER_COUNT})")).font(crate::theme::semibold(12.0)).color(tokens.text)).selectable(false));
    remember(ui, "world.section.layers", &hdr);

    if let Some(selected_layer) = layers.get(usize::from(active_layer)) {
        blend_and_alpha_row(app, ui, canvas, active_layer, selected_layer, can_edit, can_dispatch, &tokens);
        opacity_and_rename_row(app, ui, canvas, active_layer, selected_layer, can_edit, can_dispatch, &tokens);
    }

    ui.spacing_mut().item_spacing.y = 2.0;

    // Fixed 8-layer stack displayed top-to-bottom (`display_order.iter().rev()`) inside a single
    // pane-local `ScrollArea` (no outer `ScrollArea` wraps the stacked dock), with
    // `below_stack_notices` pinned as a non-scrolling fixed footer directly underneath (`UDB-04`).
    let mut action: Option<LayerRowAction> = None;
    let active_locked = layers.get(usize::from(active_layer)).is_some_and(|l| l.locked);
    let active_lock_alpha = layers.get(usize::from(active_layer)).is_some_and(|l| l.lock_alpha);
    let active_hidden = layer_is_hidden(hidden_mask, active_layer);
    let now = app.ui.world.last_time.unwrap_or_else(|| ui.input(|i| i.time));
    let footer_h = 2.0 + NOTICE_SLOT_HEIGHT + if hidden_mask != 0 { 2.0 + 22.0 } else { 0.0 } + 2.0;
    let scroll_max_h = (ui.available_height() - footer_h).max(40.0);
    egui::ScrollArea::vertical()
        .id_salt("world-dock-layers-scroll")
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .max_height(scroll_max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.5;
            for (rev_idx, &layer_id) in display_order.iter().rev().enumerate() {
                let Some(layer) = layers.get(usize::from(layer_id)) else {
                    continue;
                };
                let state = RowState {
                    canvas,
                    layer_id,
                    stack_idx: LAYER_COUNT.saturating_sub(1).saturating_sub(rev_idx),
                    is_active: layer_id == active_layer,
                    is_hidden: layer_is_hidden(hidden_mask, layer_id),
                    is_renaming: app.ui.world.renaming_layer.as_ref().is_some_and(|(id, _)| *id == layer_id),
                    idle,
                    can_edit,
                    can_dispatch,
                    now,
                };
                layer_row(app, ui, layer, state, &tokens, &mut action);
            }
        });

    // Render active-layer lock/hidden/alpha-lock notices (in a fixed-height slot) and unhide chip
    // as a fixed non-scrolling footer below the 8-layer stack so toggling visibility or lock never
    // shifts rows or clips the badge on compact panes.
    below_stack_notices(app, ui, active_locked, active_hidden, active_lock_alpha, hidden_mask, idle, &tokens);

    if let Some(act) = action {
        let now = ui.input(|i| i.time);
        apply_action(app, ui.ctx(), canvas, &layer_order, now, act, can_dispatch);
        ui.ctx().request_discard("world layers panel action");
        ui.ctx().request_repaint();
    }
}

pub(super) fn resolve_opacity_drag_stop(dragged: Option<f32>, new_val: f32, changed: bool) -> f32 {
    if changed { new_val } else { dragged.unwrap_or(new_val) }
}

fn layer_is_hidden(hidden_mask: u8, layer_id: u8) -> bool {
    1u8.checked_shl(u32::from(layer_id)).is_some_and(|bit| (hidden_mask & bit) != 0)
}

/// Dispatch an immediate `komaphone.world.updateLayer` edit, merging any pending debounced opacity
/// edit targeting the same `(canvas, layer)` so a just-released opacity drag is never clobbered.
pub(super) fn dispatch_immediate_layer_update(
    app: &mut PhotocraftApp,
    canvas: super::CanvasId,
    layer: u8,
    mut fields: serde_json::Map<String, serde_json::Value>,
) {
    fields.insert("layer".into(), json!(layer));
    if let Some((pending_canvas, pending_layer, pending_opacity, _)) = app.ui.world.pending_layer_opacity
        && pending_canvas == canvas
        && pending_layer == layer
    {
        app.ui.world.pending_layer_opacity = None;
        fields.insert("opacity".into(), json!(pending_opacity));
    }
    run(app, "komaphone.world.updateLayer", serde_json::Value::Object(fields));
}

/// Theme-token `(fill, border, foreground)` styling for the Alpha Lock toggle chip (`TBF-04`).
pub(super) fn alpha_lock_chip_colors(
    tokens: &Tokens,
    active: bool,
    enabled: bool,
    hovered: bool,
    pressed: bool,
) -> (egui::Color32, egui::Color32, egui::Color32) {
    if !enabled {
        return (tokens.field, tokens.field_border, tokens.text_faint);
    }
    if active {
        let fg = tokens.accent_soft_text_pair(tokens.dock).0;
        let fill = if pressed {
            tokens.pressed
        } else if hovered {
            mix_color(tokens.accent_soft, tokens.hover, 0.25)
        } else {
            tokens.accent_soft
        };
        let fg = if pressed && contrast_ratio(fg, fill) < 4.5 { tokens.text } else { fg };
        return (fill, tokens.accent_border, fg);
    }
    let fill = if pressed {
        tokens.pressed
    } else if hovered {
        tokens.hover
    } else {
        tokens.field
    };
    let border = if hovered { tokens.accent_border } else { tokens.field_border };
    let fg = if hovered || pressed { tokens.text } else { tokens.accessible_meta_on(fill) };
    (fill, border, fg)
}

#[allow(clippy::too_many_arguments)]
fn blend_and_alpha_row(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    canvas: super::CanvasId,
    active_layer: u8,
    selected_layer: &WorldLayer,
    can_edit: bool,
    can_dispatch: bool,
    tokens: &Tokens,
) {
    let mut chosen_blend: Option<LayerBlendMode> = None;
    let mut toggle_alpha = false;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let blend_w = (ui.available_width() - 74.0).clamp(96.0, 136.0);
        let combo_resp = ui
            .add_enabled_ui(can_edit, |ui| {
                craft_ui::ComboBox::from_id_salt("world-layer-blend-mode")
                    .selected_text(selected_layer.blend_mode.label())
                    .width(blend_w)
                    .height(380.0)
                    .icon(crate::widgets::chevron_icon)
                    .show_ui(ui, |ui| {
                        ui.set_min_width(136.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.spacing_mut().button_padding = vec2(6.0, 1.5);
                        ui.spacing_mut().interact_size.y = 18.0;
                        for (group_idx, group) in BLEND_MODE_GROUPS.iter().enumerate() {
                            if group_idx > 0 {
                                ui.add_space(2.0);
                                crate::widgets::hairline(ui);
                                ui.add_space(2.0);
                            }
                            for &mode in *group {
                                let item = ui.selectable_label(mode == selected_layer.blend_mode, mode.label());
                                if item.clicked() && mode != selected_layer.blend_mode {
                                    chosen_blend = Some(mode);
                                }
                            }
                        }
                    })
                    .response
            })
            .inner;
        let combo_tip = "Shared layer blend mode (visible to everyone)";
        combo_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, can_edit, format!("Blend Mode: {}", selected_layer.blend_mode.label())));
        let combo_resp = combo_resp.on_hover_text(combo_tip).on_disabled_hover_text(combo_tip);
        remember(ui, "world.layer.blendMode", &combo_resp);

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let alpha_enabled = can_edit && !selected_layer.locked;
            let active_visual = alpha_enabled && selected_layer.lock_alpha;
            let label = "Alpha";
            let font = if active_visual { crate::theme::semibold(11.0) } else { FontId::proportional(11.0) };
            let text_w = ui
                .painter()
                .layout_no_wrap(label.to_owned(), crate::theme::semibold(11.0), tokens.text)
                .size()
                .x
                .max(ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(11.0), tokens.text).size().x);
            let icon_side = 12.5_f32;
            let chip_w = (6.0 + icon_side + 4.0 + text_w + 6.0).ceil().min(ui.available_width().max(48.0));
            let (rect, chip_resp) = ui.add_enabled_ui(alpha_enabled, |ui| ui.allocate_exact_size(vec2(chip_w, 22.0), Sense::click())).inner;
            if ui.is_rect_visible(rect) {
                let (fill, border, fg) = alpha_lock_chip_colors(
                    tokens,
                    selected_layer.lock_alpha,
                    alpha_enabled,
                    alpha_enabled && chip_resp.hovered(),
                    alpha_enabled && chip_resp.is_pointer_button_down_on(),
                );
                ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
                let icon_rect = Rect::from_min_size(pos2(rect.left() + 6.0, rect.center().y - icon_side * 0.5), vec2(icon_side, icon_side));
                icons::paint(ui, icon_rect, "grid-3x3", icon_side, fg);
                let galley = crate::tab_strip::elided(ui, label, font, fg, (rect.width() - icon_side - 14.0).max(8.0));
                ui.painter().galley(pos2(icon_rect.right() + 4.0, rect.center().y - galley.size().y * 0.5), galley, fg);
            }
            chip_resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, alpha_enabled, selected_layer.lock_alpha, "Lock transparent pixels"));
            let alpha_tip = if selected_layer.locked {
                "Included while full layer lock is active"
            } else if !can_edit {
                "Exit playback or finish stroke to change Alpha Lock"
            } else if selected_layer.lock_alpha {
                "Alpha lock is on — painting stays inside existing pixels (shared)"
            } else {
                "Lock transparent pixels (shared) — paint only inside existing pixels"
            };
            let chip_resp = if alpha_enabled { chip_resp.on_hover_cursor(CursorIcon::PointingHand) } else { chip_resp };
            let chip_resp = chip_resp.on_hover_text(alpha_tip).on_disabled_hover_text(alpha_tip);
            remember(ui, "world.layer.lockAlpha", &chip_resp);
            if alpha_enabled && chip_resp.clicked() && can_dispatch {
                toggle_alpha = true;
            }
        });
    });

    if can_dispatch {
        if let Some(mode) = chosen_blend {
            let mut fields = serde_json::Map::new();
            fields.insert("blend_mode".into(), json!(mode));
            dispatch_immediate_layer_update(app, canvas, active_layer, fields);
        } else if toggle_alpha {
            let mut fields = serde_json::Map::new();
            fields.insert("lock_alpha".into(), json!(!selected_layer.lock_alpha));
            dispatch_immediate_layer_update(app, canvas, active_layer, fields);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn opacity_and_rename_row(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    canvas: super::CanvasId,
    active_layer: u8,
    selected_layer: &WorldLayer,
    can_edit: bool,
    can_dispatch: bool,
    tokens: &Tokens,
) {
    let committed_opacity = selected_layer.opacity.clamp(0.0, 1.0);
    let pending_opacity = app.ui.world.pending_layer_opacity.filter(|(c, l, _, _)| *c == canvas && *l == active_layer).map(|(_, _, v, _)| v);
    let shown_opacity = app.ui.world.layer_opacity_drag.filter(|(l, _)| *l == active_layer).map(|(_, v)| v).or(pending_opacity).unwrap_or(committed_opacity);
    let mut pct = (shown_opacity * 100.0).round();
    let mut commit_opacity: Option<f32> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.spacing_mut().interact_size.x = 32.0;
        ui.spacing_mut().button_padding = vec2(5.0, 2.0);
        let op_label = ui.add(egui::Label::new(RichText::new("Opacity (shared)").size(10.5).color(tokens.text_dim)).selectable(false));
        let slider_w = (ui.available_width() - 96.0).clamp(32.0, 72.0);
        let slider_resp = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = slider_w;
                ui.add_enabled(can_edit, egui::Slider::new(&mut pct, 0.0..=100.0).show_value(false)).labelled_by(op_label.id)
            })
            .inner;
        let drag_resp =
            ui.add_enabled(can_edit, egui::DragValue::new(&mut pct).range(0.0..=100.0).speed(1.0).max_decimals(0).suffix("%")).labelled_by(op_label.id);
        let dragging = slider_resp.dragged() || drag_resp.dragged();
        let stopped = slider_resp.drag_stopped() || drag_resp.drag_stopped();
        let changed = slider_resp.changed() || drag_resp.changed();
        let op_resp = slider_resp.union(drag_resp);
        // Place the shared-opacity tooltip *above* the slider row so it never covers Layers 8/7 (`EW-28`).
        if op_resp.hovered() || op_label.hovered() {
            egui::Popup::from_response(&op_resp)
                .id(egui::Id::unique("world-layer-opacity-tooltip"))
                .kind(egui::PopupKind::Tooltip)
                .open(true)
                .align(egui::RectAlign::TOP_START)
                .align_alternatives(&[egui::RectAlign::TOP_END, egui::RectAlign::LEFT_START])
                .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
                .show(|ui| {
                    ui.add(egui::Label::new(RichText::new("Shared layer opacity (visible to everyone)").size(11.0).color(tokens.text)).selectable(false));
                });
        }
        remember(ui, "world.layer.opacity", &op_resp);

        let new_val = (pct / 100.0).clamp(0.0, 1.0);
        if dragging {
            app.ui.world.layer_opacity_drag = Some((active_layer, new_val));
            if app.ui.world.pending_layer_opacity.is_some_and(|(c, l, _, _)| c == canvas && l == active_layer) {
                app.ui.world.pending_layer_opacity = None;
            }
        } else if stopped {
            let dragged = app.ui.world.layer_opacity_drag.take().map(|(_, v)| v);
            let final_val = resolve_opacity_drag_stop(dragged, new_val, changed);
            if (final_val - committed_opacity).abs() > 1e-4 {
                commit_opacity = Some(final_val);
            } else if app.ui.world.pending_layer_opacity.is_some_and(|(c, l, _, _)| c == canvas && l == active_layer) {
                app.ui.world.pending_layer_opacity = None;
            }
        } else if changed {
            app.ui.world.layer_opacity_drag = None;
            if (new_val - committed_opacity).abs() > 1e-4 {
                commit_opacity = Some(new_val);
            } else if app.ui.world.pending_layer_opacity.is_some_and(|(c, l, _, _)| c == canvas && l == active_layer) {
                app.ui.world.pending_layer_opacity = None;
            }
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let rename_btn = ui
                .add_enabled(
                    can_edit,
                    egui::Button::new(RichText::new("Rename").size(11.0).color(if can_edit { tokens.text } else { tokens.text_faint }))
                        .fill(tokens.field)
                        .stroke(Stroke::new(1.0, tokens.field_border))
                        .corner_radius(CornerRadius::same(CHIP_RADIUS)),
                )
                .on_hover_text("Rename the active layer for everyone");
            remember(ui, "world.layer.rename", &rename_btn);
            if rename_btn.clicked() && can_dispatch {
                start_rename(app, ui.ctx(), active_layer, &selected_layer.name);
            }
        });
    });

    if let Some(opacity) = commit_opacity
        && can_dispatch
    {
        // If another layer still has a debounced opacity update, flush it first so it is not lost.
        if let Some((prev_canvas, prev_layer, prev_opacity, _)) = app.ui.world.pending_layer_opacity.take()
            && prev_canvas == canvas
            && prev_layer != active_layer
        {
            run(app, "komaphone.world.updateLayer", json!({ "layer": prev_layer, "opacity": prev_opacity }));
        }
        let now = ui.input(|i| i.time);
        app.ui.world.pending_layer_opacity = Some((canvas, active_layer, opacity, now + LAYER_COMMIT_DEBOUNCE_SECS));
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(LAYER_COMMIT_DEBOUNCE_SECS));
    }
}

#[derive(Clone, Copy)]
struct RowState {
    canvas: super::CanvasId,
    layer_id: u8,
    stack_idx: usize,
    is_active: bool,
    is_hidden: bool,
    is_renaming: bool,
    idle: bool,
    can_edit: bool,
    can_dispatch: bool,
    now: f64,
}

fn layer_row(app: &mut PhotocraftApp, ui: &mut egui::Ui, layer: &WorldLayer, state: RowState, tokens: &Tokens, action: &mut Option<LayerRowAction>) {
    let layer_id = state.layer_id;
    ui.push_id(("world-layer-row", layer_id), |ui| {
        let row_w = (ui.available_width() - 2.0).max(120.0);
        let (row_rect, _) = ui.allocate_exact_size(vec2(row_w, LAYER_ROW_HEIGHT), Sense::hover());
        if state.is_active {
            ui.painter().rect_filled(row_rect, CornerRadius::same(CHIP_RADIUS), tokens.accent_soft);
            ui.painter().rect_stroke(row_rect, CornerRadius::same(CHIP_RADIUS), Stroke::new(1.0, tokens.accent_border), StrokeKind::Inside);
        }

        let inner = row_rect.shrink2(vec2(2.0, 0.0));
        let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
        child.spacing_mut().item_spacing.x = 2.0;

        let active_colors = state.is_active.then(|| {
            let (fg, meta) = tokens.accent_soft_text_pair(tokens.dock);
            let bg = composite_over(tokens.accent_soft, tokens.dock);
            let dimmed = mix_color(meta, bg, 0.35);
            let lock_active = if contrast_ratio(tokens.warning, bg) >= 3.0 { tokens.warning } else { fg };
            (fg, meta, dimmed, lock_active)
        });

        // 1. Personal Eye toggle (local view only).
        let eye_icon = if state.is_hidden { "eye-off" } else { "eye" };
        let eye_tint = if let Some((fg, meta, dimmed, _)) = active_colors {
            if !state.idle {
                dimmed
            } else if state.is_hidden {
                meta
            } else {
                fg
            }
        } else if !state.idle || state.is_hidden {
            tokens.text_faint
        } else {
            tokens.text
        };
        let eye_resp = icon_action_button(&mut child, eye_icon, ICON_BUTTON_SIDE, 14.0, eye_tint, state.idle, "Hide/show on your screen only");
        remember(&child, &format!("world.layer.{layer_id}.eye"), &eye_resp);
        if eye_resp.clicked() && !app.ui.world.unfinished() {
            *action = Some(LayerRowAction::SetHidden { layer: layer_id, hidden: !state.is_hidden });
        }

        // 2. Right-aligned controls (Lock, Up, Down) + middle Name/Rename.
        child.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 1.0;

            let can_down = state.can_edit && state.stack_idx > 0;
            let down_tint = if let Some((_, meta, dimmed, _)) = active_colors {
                if can_down { meta } else { dimmed }
            } else if can_down {
                tokens.text_dim
            } else {
                tokens.text_faint
            };
            let down_resp = icon_action_button(ui, "chevron-down", ICON_BUTTON_SIDE, 13.0, down_tint, can_down, "Move layer down (shared)");
            remember(ui, &format!("world.layer.{layer_id}.down"), &down_resp);
            if down_resp.clicked() && state.can_dispatch {
                *action = Some(LayerRowAction::Reorder { layer: layer_id, direction: "down" });
            }

            let can_up = state.can_edit && state.stack_idx + 1 < LAYER_COUNT;
            let up_tint = if let Some((_, meta, dimmed, _)) = active_colors {
                if can_up { meta } else { dimmed }
            } else if can_up {
                tokens.text_dim
            } else {
                tokens.text_faint
            };
            let up_resp = icon_action_button(ui, "chevron-up", ICON_BUTTON_SIDE, 13.0, up_tint, can_up, "Move layer up (shared)");
            remember(ui, &format!("world.layer.{layer_id}.up"), &up_resp);
            if up_resp.clicked() && state.can_dispatch {
                *action = Some(LayerRowAction::Reorder { layer: layer_id, direction: "up" });
            }

            let lock_icon = if layer.locked { "lock" } else { "lock-open" };
            let lock_tint = if let Some((_, meta, dimmed, lock_active)) = active_colors {
                if !state.can_edit {
                    dimmed
                } else if layer.locked {
                    lock_active
                } else {
                    meta
                }
            } else if state.can_edit && layer.locked {
                tokens.warning
            } else {
                tokens.text_faint
            };
            let lock_tip = if layer.locked { "Unlock layer for everyone" } else { "Lock layer for everyone" };
            let lock_resp = icon_action_button(ui, lock_icon, ICON_BUTTON_SIDE, 13.0, lock_tint, state.can_edit, lock_tip);
            remember(ui, &format!("world.layer.{layer_id}.lock"), &lock_resp);
            if lock_resp.clicked() && state.can_dispatch {
                *action = Some(LayerRowAction::SetLocked { layer: layer_id, locked: !layer.locked });
            }

            if layer.lock_alpha {
                let alpha_tint = if let Some((fg, _, dimmed, _)) = active_colors {
                    if layer.locked || !state.can_edit { dimmed } else { fg }
                } else if layer.locked {
                    tokens.text_faint
                } else {
                    tokens.text_dim
                };
                let (alpha_rect, alpha_resp) = ui.allocate_exact_size(vec2(15.0, LAYER_ROW_HEIGHT), Sense::hover());
                icons::paint(ui, alpha_rect, "grid-3x3", 13.0, alpha_tint);
                alpha_resp.on_hover_text("Alpha lock is on — painting stays inside existing pixels");
                ui.add_space(3.0);
            }

            let effective_opacity = app
                .ui
                .world
                .layer_opacity_drag
                .filter(|(l, _)| state.is_active && *l == layer_id)
                .map(|(_, v)| v)
                .or_else(|| app.ui.world.pending_layer_opacity.filter(|(c, l, _, _)| *c == state.canvas && *l == layer_id).map(|(_, _, v, _)| v))
                .unwrap_or(layer.opacity)
                .clamp(0.0, 1.0);
            let pct_shown = (effective_opacity * 100.0).round() as u32;
            if pct_shown < 100 {
                let pct_color = active_colors.map_or(tokens.text_faint, |(_, meta, _, _)| meta);
                ui.add(egui::Label::new(RichText::new(format!("{pct_shown}%")).size(10.0).color(pct_color)).selectable(false));
            }
            if !layer.blend_mode.is_normal() {
                if pct_shown < 100 {
                    ui.add_space(2.0);
                }
                let badge_color = active_colors.map_or(tokens.text_dim, |(_, meta, _, _)| meta);
                ui.add(egui::Label::new(RichText::new(layer.blend_mode.short_badge()).size(10.0).color(badge_color)).selectable(false))
                    .on_hover_text(format!("Blend mode: {}", layer.blend_mode.label()));
            }

            let peer_indicators = super::collaborators::layer_peer_indicators(app, state.now, layer_id);
            layer_row_name(app, ui, layer, state, pct_shown, &peer_indicators, tokens, action);
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn layer_row_name(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    layer: &WorldLayer,
    state: RowState,
    pct_shown: u32,
    peer_indicators: &[super::collaborators::LayerPeerIndicator],
    tokens: &Tokens,
    action: &mut Option<LayerRowAction>,
) {
    let name_w = ui.available_width().max(40.0);
    if state.is_renaming {
        if let Some((_, buf)) = app.ui.world.renaming_layer.as_mut() {
            let edit_resp = ui.add_sized(vec2(name_w, 22.0), egui::TextEdit::singleline(buf).char_limit(MAX_LAYER_NAME_BYTES).hint_text("Layer name"));
            remember(ui, "world.layer.rename.input", &edit_resp);
            let focus_key = rename_focus_id();
            let needs_focus = ui.ctx().data_mut(|d| d.get_temp::<bool>(focus_key).unwrap_or(false));
            if needs_focus {
                edit_resp.request_focus();
                ui.ctx().data_mut(|d| d.insert_temp(focus_key, false));
            }
            let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
            if esc {
                *action = Some(LayerRowAction::CancelRename);
            } else if enter || (!needs_focus && edit_resp.lost_focus()) {
                *action = Some(LayerRowAction::CommitRename { layer: state.layer_id, name: buf.clone(), previous: layer.name.clone() });
            }
        }
        return;
    }

    let (label_rect, select_resp) = ui.allocate_exact_size(vec2(name_w, LAYER_ROW_HEIGHT), Sense::click());
    if select_resp.hovered() && !state.is_active {
        ui.painter().rect_filled(label_rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
    }
    let text_color = if state.is_active {
        let (active_fg, active_meta) = tokens.accent_soft_text_pair(tokens.dock);
        if state.is_hidden { active_meta } else { active_fg }
    } else if state.is_hidden {
        tokens.text_faint
    } else {
        tokens.text_dim
    };
    let dots_w = if peer_indicators.is_empty() { 0.0 } else { (peer_indicators.len() as f32) * 8.0 + 4.0 };
    let font = if state.is_active { crate::theme::semibold(12.0) } else { FontId::proportional(12.0) };
    let galley = crate::tab_strip::elided(ui, &layer.name, font, text_color, (name_w - dots_w - 6.0).max(8.0));
    ui.painter().galley(pos2(label_rect.left() + 4.0, label_rect.center().y - galley.size().y * 0.5), galley, text_color);
    if !peer_indicators.is_empty() {
        let row_bg = if state.is_active { composite_over(tokens.accent_soft, tokens.dock) } else { tokens.dock };
        let mut dot_x = label_rect.right() - 6.0;
        for peer in peer_indicators.iter().rev() {
            super::collaborators::paint_layer_peer_dot(ui.painter(), pos2(dot_x, label_rect.center().y), peer, row_bg, text_color);
            dot_x -= 8.0;
        }
    }

    let peer_note = super::collaborators::format_layer_peer_tooltip(peer_indicators);
    let tip = format!(
        "{} · {} · {pct_shown}%{}{}{}{peer_note}\nClick to select · Double-click to rename",
        layer.name,
        layer.blend_mode.label(),
        if layer.lock_alpha { " · Alpha locked" } else { "" },
        if layer.locked { " · Locked" } else { "" },
        if state.is_hidden { " · Hidden locally" } else { "" }
    );
    let select_resp = select_resp.on_hover_text(tip).on_hover_cursor(CursorIcon::PointingHand);
    remember(ui, &format!("world.layer.{}.select", state.layer_id), &select_resp);
    if select_resp.double_clicked() && state.can_dispatch {
        *action = Some(LayerRowAction::StartRename { layer: state.layer_id, current: layer.name.clone() });
    } else if select_resp.clicked() && state.idle && !app.ui.world.unfinished() {
        *action = Some(LayerRowAction::Select { layer: state.layer_id });
    }
}

#[allow(clippy::too_many_arguments)]
fn below_stack_notices(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    active_locked: bool,
    active_hidden: bool,
    active_lock_alpha: bool,
    hidden_mask: u8,
    idle: bool,
    tokens: &Tokens,
) {
    // Reserve a fixed-height slot so toggling locked/hidden/alpha-lock state never shifts the controls below (`EW-28`).
    let slot_w = ui.available_width().max(40.0);
    let (slot_rect, _) = ui.allocate_exact_size(vec2(slot_w, NOTICE_SLOT_HEIGHT), Sense::hover());
    let notice = if active_locked {
        Some(("Layer is locked", tokens.warning))
    } else if active_hidden {
        Some(("This layer is hidden in your view", tokens.warning))
    } else if active_lock_alpha {
        let color = if contrast_ratio(tokens.accent_text, tokens.dock) >= 4.5 { tokens.accent_text } else { tokens.accessible_meta_on(tokens.dock) };
        Some(("Alpha lock on — painting stays inside existing pixels", color))
    } else {
        None
    };
    if let Some((text, color)) = notice
        && ui.is_rect_visible(slot_rect)
    {
        let notice_size = if text.len() > 36 { 10.0 } else { 11.5 };
        let galley = crate::tab_strip::elided(ui, text, FontId::proportional(notice_size), color, (slot_rect.width() - 2.0).max(8.0));
        ui.painter().galley(pos2(slot_rect.left(), slot_rect.center().y - galley.size().y * 0.5), galley, color);
    }

    if hidden_mask == 0 {
        forget_rect(ui.ctx(), "world.hiddenLayersBadge");
        return;
    }

    let hidden_count = hidden_mask.count_ones();
    let label = format!("{hidden_count} hidden — Show all");
    let text_color = if idle { tokens.text } else { tokens.text_faint };
    let max_text_w = (ui.available_width() - 28.0).max(40.0);
    let galley = crate::tab_strip::elided(ui, &label, FontId::proportional(11.5), text_color, max_text_w);
    let chip_w = (28.0 + galley.size().x).min(ui.available_width().max(40.0));
    let sense = if idle { Sense::click() } else { Sense::hover() };
    let (rect, chip_resp) = ui.allocate_exact_size(vec2(chip_w, 22.0), sense);
    if ui.is_rect_visible(rect) {
        let fill = if idle && chip_resp.is_pointer_button_down_on() {
            tokens.pressed
        } else if idle && chip_resp.hovered() {
            tokens.hover
        } else {
            tokens.field
        };
        let border = if idle && (chip_resp.hovered() || chip_resp.has_focus()) { tokens.accent_border } else { tokens.card_border };
        ui.painter().rect(rect, CornerRadius::same(CHIP_RADIUS), fill, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().circle_filled(pos2(rect.left() + 11.5, rect.center().y), 3.0, tokens.warning);
        ui.painter().galley(pos2(rect.left() + 20.0, rect.center().y - galley.size().y * 0.5), galley, text_color);
    }
    chip_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, idle, &label));
    let chip_resp = if idle { chip_resp.on_hover_cursor(CursorIcon::PointingHand) } else { chip_resp };
    let chip_resp = chip_resp.on_hover_text("Layers hidden on your screen only. Click to show all layers.");
    remember(ui, "world.hiddenLayersBadge", &chip_resp);
    if chip_resp.clicked() && idle && !app.ui.world.unfinished() {
        for layer_idx in 0..8u8 {
            if layer_is_hidden(hidden_mask, layer_idx) {
                run(app, "komaphone.world.setLayerHidden", json!({ "layer": layer_idx, "hidden": false }));
            }
        }
        ui.ctx().request_discard("world layers show all");
        ui.ctx().request_repaint();
    }
}

fn apply_action(
    app: &mut PhotocraftApp,
    ctx: &egui::Context,
    canvas: super::CanvasId,
    committed_order: &[u8; LAYER_COUNT],
    now: f64,
    action: LayerRowAction,
    can_dispatch: bool,
) {
    match action {
        LayerRowAction::Select { layer } => {
            run(app, "komaphone.world.setActiveLayer", json!({ "layer": layer }));
        }
        LayerRowAction::SetHidden { layer, hidden } => {
            run(app, "komaphone.world.setLayerHidden", json!({ "layer": layer, "hidden": hidden }));
        }
        LayerRowAction::SetLocked { layer, locked } => {
            let mut fields = serde_json::Map::new();
            fields.insert("locked".into(), json!(locked));
            dispatch_immediate_layer_update(app, canvas, layer, fields);
        }
        LayerRowAction::Reorder { layer, direction } => {
            let mut order = app.ui.world.pending_layer_order.filter(|(c, _, _)| *c == canvas).map_or(*committed_order, |(_, o, _)| o);
            if let Some(pos) = order.iter().position(|&id| id == layer) {
                let target = match direction {
                    "up" if pos + 1 < LAYER_COUNT => Some(pos + 1),
                    "down" if pos > 0 => Some(pos - 1),
                    _ => None,
                };
                if let Some(other) = target {
                    order.swap(pos, other);
                    if order == *committed_order {
                        app.ui.world.pending_layer_order = None;
                    } else {
                        app.ui.world.pending_layer_order = Some((canvas, order, now + LAYER_COMMIT_DEBOUNCE_SECS));
                        ctx.request_repaint_after(std::time::Duration::from_secs_f64(LAYER_COMMIT_DEBOUNCE_SECS));
                    }
                }
            }
        }
        LayerRowAction::StartRename { layer, current } => {
            start_rename(app, ctx, layer, &current);
        }
        LayerRowAction::CancelRename => {
            app.ui.world.renaming_layer = None;
        }
        LayerRowAction::CommitRename { layer, name, previous } => {
            app.ui.world.renaming_layer = None;
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_LAYER_NAME_BYTES {
                app.ui.world.message = Some("Layer name must be 1 to 96 UTF-8 bytes.".into());
            } else if trimmed != previous && can_dispatch {
                let mut fields = serde_json::Map::new();
                fields.insert("name".into(), json!(trimmed));
                dispatch_immediate_layer_update(app, canvas, layer, fields);
            }
        }
    }
}

fn rename_focus_id() -> egui::Id {
    egui::Id::unique("world-layer-rename-focus")
}

fn start_rename(app: &mut PhotocraftApp, ctx: &egui::Context, layer: u8, current: &str) {
    app.ui.world.renaming_layer = Some((layer, current.to_owned()));
    ctx.data_mut(|d| d.insert_temp(rename_focus_id(), true));
}

fn icon_action_button(ui: &mut egui::Ui, icon_name: &str, box_side: f32, icon_size: f32, tint: egui::Color32, enabled: bool, tooltip: &str) -> egui::Response {
    let tokens = Tokens::get(ui.ctx());
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(box_side, box_side), sense);
    let (hover_bg, final_tint) = if enabled && resp.is_pointer_button_down_on() {
        (Some(tokens.pressed), if contrast_ratio(tint, tokens.pressed) >= 3.0 { tint } else { tokens.text })
    } else if enabled && resp.hovered() {
        (Some(tokens.hover), if contrast_ratio(tint, tokens.hover) >= 3.0 { tint } else { tokens.text })
    } else {
        (None, tint)
    };
    if let Some(bg) = hover_bg {
        ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), bg);
    }
    icons::paint(ui, rect, icon_name, icon_size, final_tint);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tooltip));
    let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    resp.on_hover_text(tooltip).on_disabled_hover_text(tooltip)
}

enum LayerRowAction {
    Select { layer: u8 },
    SetHidden { layer: u8, hidden: bool },
    SetLocked { layer: u8, locked: bool },
    Reorder { layer: u8, direction: &'static str },
    StartRename { layer: u8, current: String },
    CancelRename,
    CommitRename { layer: u8, name: String, previous: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeKind;
    use photocraft_engine::scene::{
        CanvasId, OwnerId, coordinates,
        shared::{DeviceId, WorldState},
        world_protocol::CanvasSummary,
    };
    use photocraft_engine::worlds::{Account, Canvas, Viewer};
    use std::sync::Arc;

    #[test]
    fn blend_mode_groups_cover_all_16_modes_without_duplicates() {
        let flat: Vec<LayerBlendMode> = BLEND_MODE_GROUPS.iter().flat_map(|g| g.iter().copied()).collect();
        assert_eq!(flat.len(), LayerBlendMode::ALL.len());
        assert_eq!(flat.as_slice(), &LayerBlendMode::ALL);
    }

    #[test]
    fn alpha_lock_chip_colors_maintain_aa_contrast_across_all_14_themes() {
        for kind in ThemeKind::ALL {
            let ctx = egui::Context::default();
            PhotocraftApp::setup_context(&ctx, kind);
            let tokens = Tokens::get(&ctx);

            let (active_fill, _, active_fg) = alpha_lock_chip_colors(&tokens, true, true, false, false);
            let active_bg = composite_over(active_fill, tokens.dock);
            let active_cr = contrast_ratio(active_fg, active_bg);
            assert!(active_cr >= 4.5, "{kind:?} active Alpha Lock chip contrast {active_cr:.2} < 4.5");

            let (idle_fill, _, idle_fg) = alpha_lock_chip_colors(&tokens, false, true, false, false);
            let idle_bg = composite_over(idle_fill, tokens.dock);
            let idle_cr = contrast_ratio(idle_fg, idle_bg);
            assert!(idle_cr >= 4.5, "{kind:?} inactive Alpha Lock chip contrast {idle_cr:.2} < 4.5");

            let (dis_fill, dis_border, dis_fg) = alpha_lock_chip_colors(&tokens, true, false, false, false);
            assert_eq!((dis_fill, dis_border, dis_fg), (tokens.field, tokens.field_border, tokens.text_faint));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn make_sqlite_layers_app() -> (PhotocraftApp, egui::Context, CanvasId, tempfile::TempDir) {
        let cid = CanvasId::new(&"9".repeat(32)).unwrap();
        let owner = OwnerId::new(&"8".repeat(32)).unwrap();
        let dev = DeviceId::new(&"7".repeat(32)).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let mut session = photocraft_engine::Session::new();
        session.enable_worlds(tmp.path().join("layers.sqlite"), Default::default()).unwrap();
        session.world_open(cid).unwrap();
        let world = Arc::new(WorldState::new(cid, owner, "TBF04 Layers".into()).unwrap());
        let summary = CanvasSummary {
            canvas: cid,
            owner,
            name: world.name.clone(),
            initial_name: world.name.clone(),
            revision: 0,
            epoch: 1,
            updated_ms: 0,
            import_origin: None,
        };
        session.worlds.account = Some(Account { endpoint: "https://layers.example.invalid".into(), profile: owner, device: dev });
        session.worlds.items = vec![summary.clone()];
        session.worlds.active = Some(Canvas {
            info: summary,
            canonical: Arc::clone(&world),
            display: world,
            pending: 0,
            viewer: Viewer { camera: coordinates::home(cid), bookmarks: vec![], review: None, active_layer: 2, hidden_layers: 0 },
            notice: None,
        });
        let mut app = PhotocraftApp::new(session, crate::Services::default());
        app.ui.komaphone.enabled = true;
        app.ui.world.open = true;
        let ctx = egui::Context::default();
        PhotocraftApp::setup_context(&ctx, ThemeKind::Pro);
        (app, ctx, cid, tmp)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn immediate_blend_and_alpha_lock_merge_pending_opacity_without_clobbering() {
        let (mut app, _ctx, cid, _tmp) = make_sqlite_layers_app();
        // Queue a debounced opacity update on layer 2, then immediately change blend_mode on layer 2.
        app.ui.world.pending_layer_opacity = Some((cid, 2, 0.45, 10.0));
        let mut blend_fields = serde_json::Map::new();
        blend_fields.insert("blend_mode".into(), json!(LayerBlendMode::Multiply));
        dispatch_immediate_layer_update(&mut app, cid, 2, blend_fields);
        assert!(app.ui.world.pending_layer_opacity.is_none(), "same-layer pending opacity must be consumed & merged");
        let layer2 = &app.session.worlds.active.as_ref().unwrap().display.layers[2];
        assert_eq!(layer2.blend_mode, LayerBlendMode::Multiply);
        assert!((layer2.opacity - 0.45).abs() < 1e-4, "pending opacity must be merged into same updateLayer call, got {}", layer2.opacity);

        // Queue a debounced opacity update on layer 3, then toggle lock_alpha on layer 2: layer 3's pending opacity must remain intact!
        app.ui.world.pending_layer_opacity = Some((cid, 3, 0.30, 12.0));
        let mut alpha_fields = serde_json::Map::new();
        alpha_fields.insert("lock_alpha".into(), json!(true));
        dispatch_immediate_layer_update(&mut app, cid, 2, alpha_fields);
        assert_eq!(app.ui.world.pending_layer_opacity, Some((cid, 3, 0.30, 12.0)), "different-layer pending opacity must stay queued");
        let layer2 = &app.session.worlds.active.as_ref().unwrap().display.layers[2];
        assert!(layer2.lock_alpha);
        assert_eq!(layer2.blend_mode, LayerBlendMode::Multiply);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn alpha_lock_disabled_when_full_locked_and_notice_causes_zero_row_shift() {
        let (mut app, ctx, _cid, _tmp) = make_sqlite_layers_app();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(260.0, 500.0));

        let run_panel = |app: &mut PhotocraftApp, time: f64, events: Vec<egui::Event>| {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(rect), time: Some(time), events, ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(app, ui, true);
                });
            });
            out.textures_delta.clear();
            out
        };

        let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
            fn visit(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                visit(&cs.shape, &mut out);
            }
            out
        };

        let _ = run_panel(&mut app, 0.0, vec![]);
        let tops_before: Vec<f32> =
            (0..LAYER_COUNT).map(|id| crate::komaphone_workspace::control_rect(&ctx, &format!("world.layer.{id}.select")).unwrap().top()).collect();
        let alpha_rect = crate::komaphone_workspace::control_rect(&ctx, "world.layer.lockAlpha").expect("world.layer.lockAlpha");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "world.layer.blendMode").is_some());

        // Click Alpha Lock chip while unlocked -> enables lock_alpha and shows notice with ZERO row shift.
        let _ = run_panel(
            &mut app,
            0.1,
            vec![
                egui::Event::PointerMoved(alpha_rect.center()),
                egui::Event::PointerButton { pos: alpha_rect.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: alpha_rect.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        let out_alpha = run_panel(&mut app, 0.2, vec![]);
        assert!(app.session.worlds.active.as_ref().unwrap().display.layers[2].lock_alpha);
        let tops_alpha: Vec<f32> =
            (0..LAYER_COUNT).map(|id| crate::komaphone_workspace::control_rect(&ctx, &format!("world.layer.{id}.select")).unwrap().top()).collect();
        assert_eq!(tops_before, tops_alpha, "enabling Alpha Lock notice must cause zero row shift");
        assert!(
            collect_texts(&out_alpha.shapes).iter().any(|t| t == "Alpha lock on — painting stays inside existing pixels"),
            "expected Alpha lock notice below stack"
        );

        // Full-lock layer 2: clicking Alpha Lock chip must be ignored, and hover tooltip says "Included while full layer lock is active".
        {
            let active = app.session.worlds.active.as_mut().unwrap();
            let mut w = (*active.display).clone();
            w.layers[2].locked = true;
            active.display = Arc::new(w);
        }
        let _ = run_panel(&mut app, 0.3, vec![]);
        let _ = run_panel(
            &mut app,
            0.4,
            vec![
                egui::Event::PointerMoved(alpha_rect.center()),
                egui::Event::PointerButton { pos: alpha_rect.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: alpha_rect.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        assert!(app.session.worlds.active.as_ref().unwrap().display.layers[2].lock_alpha, "disabled Alpha Lock chip must ignore clicks while full-locked");
        // Move pointer off then back onto the disabled Alpha Lock chip (>0.1s after the click so egui's post-click tooltip suppression clears).
        let _ = run_panel(&mut app, 0.55, vec![egui::Event::PointerMoved(egui::Pos2::ZERO)]);
        let alpha_rect_locked = crate::komaphone_workspace::control_rect(&ctx, "world.layer.lockAlpha").expect("world.layer.lockAlpha locked");
        let _ = run_panel(&mut app, 0.60, vec![egui::Event::PointerMoved(alpha_rect_locked.center())]);
        let mut found_tip = false;
        let mut last_texts = Vec::new();
        for step in 1..=12 {
            let out = run_panel(&mut app, 0.60 + step as f64 * 0.15, vec![]);
            last_texts = collect_texts(&out.shapes);
            if last_texts.iter().any(|t| t.contains("Included while full layer lock is active")) {
                found_tip = true;
                break;
            }
        }
        assert!(found_tip, "disabled Alpha Lock chip must show 'Included while full layer lock is active' tooltip; saw: {last_texts:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn ew23_13_show_all_synchronizes_panel_footer_and_hidden_mask_on_presented_frame() {
        let (mut app, ctx, _cid, _tmp) = make_sqlite_layers_app();
        // Hide all 8 layers.
        app.session.worlds.active.as_mut().unwrap().viewer.hidden_layers = 0xFF;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(260.0, 500.0));

        let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
            fn visit(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                visit(&cs.shape, &mut out);
            }
            out
        };

        let run_panel = |app: &mut PhotocraftApp, time: f64, events: Vec<egui::Event>| {
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(rect), time: Some(time), events, ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(app, ui, true);
                });
            });
            out.textures_delta.clear();
            out
        };

        // Initial render shows "8 hidden (Show all)" footer badge.
        let out0 = run_panel(&mut app, 0.0, vec![]);
        let texts0 = collect_texts(&out0.shapes);
        assert!(texts0.iter().any(|t| t.contains("8 hidden")), "expected '8 hidden' footer before click: {texts0:?}");
        let badge_rect = crate::komaphone_workspace::control_rect(&ctx, "world.hiddenLayersBadge").expect("world.hiddenLayersBadge");

        // Click "Show all": because `request_discard` re-runs the frame immediately, BOTH the
        // `hidden_layers` mask AND the presented panel shapes on THIS VERY FRAME must be synchronized!
        let out_clicked = run_panel(
            &mut app,
            0.1,
            vec![
                egui::Event::PointerMoved(badge_rect.center()),
                egui::Event::PointerButton { pos: badge_rect.center(), button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE },
                egui::Event::PointerButton { pos: badge_rect.center(), button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE },
            ],
        );
        assert_eq!(app.session.worlds.active.as_ref().unwrap().viewer.hidden_layers, 0, "hidden_layers mask must be 0 after Show all");
        let texts_clicked = collect_texts(&out_clicked.shapes);
        assert!(
            !texts_clicked.iter().any(|t| t.contains("hidden")),
            "presented frame after Show all must immediately drop stale hidden-count footer (zero 1-frame desync): {texts_clicked:?}"
        );
    }
}
