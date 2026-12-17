//! Compact 8-layer stack panel for Shared Canvases.
//!
//! All durable layer edits (`updateLayer`, `reorderLayers`) and viewer preferences
//! (`setActiveLayer`, `setLayerHidden`) go through the engine command seam.
use super::{PhotocraftApp, Tokens, json, remember, reviewing, run};
use crate::icons;
use crate::komaphone_workspace::{forget_rect, forget_rects as forget_control_rects};
use egui::{Align, CornerRadius, CursorIcon, FontId, Layout, RichText, Sense, Stroke, StrokeKind, UiBuilder, pos2, vec2};
use photocraft_engine::scene::shared::{LAYER_COUNT, WorldLayer};

const MAX_LAYER_NAME_BYTES: usize = 96;
const LAYER_ROW_HEIGHT: f32 = 26.0;
const ICON_BUTTON_SIDE: f32 = 24.0;
const CHIP_RADIUS: u8 = 3;

const STATIC_CONTROL_IDS: [&str; 5] =
    ["world.section.layers", "world.layer.opacity", "world.layer.rename", "world.layer.rename.input", "world.hiddenLayersBadge"];

pub(super) fn forget_rects(ctx: &egui::Context) {
    forget_control_rects(ctx, STATIC_CONTROL_IDS);
    for layer_id in 0..LAYER_COUNT {
        for suffix in ["eye", "lock", "up", "down", "select"] {
            forget_rect(ctx, &format!("world.layer.{layer_id}.{suffix}"));
        }
    }
}

pub(super) fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let tokens = Tokens::get(ui.ctx());
    let Some((active_layer, hidden_mask, layers, layer_order)) = app
        .session
        .worlds
        .active
        .as_ref()
        .map(|active| (active.viewer.active_layer, active.viewer.hidden_layers, active.display.layers.clone(), active.display.layer_order))
    else {
        forget_rects(ui.ctx());
        ui.add(egui::Label::new(RichText::new("Open or create a canvas to edit layers.").size(11.5).color(tokens.text_dim)).wrap().selectable(false));
        return;
    };

    if app.ui.world.layer_opacity_drag.is_some_and(|(l, _)| l != active_layer) {
        app.ui.world.layer_opacity_drag = None;
    }
    if app.ui.world.renaming_layer.is_none() {
        forget_rect(ui.ctx(), "world.layer.rename.input");
    }

    let can_edit = idle && !reviewing(app);
    let can_dispatch = !app.ui.world.unfinished() && !reviewing(app);

    let hdr =
        ui.add(egui::Label::new(RichText::new(format!("Layers ({LAYER_COUNT})")).font(crate::theme::semibold(12.0)).color(tokens.text)).selectable(false));
    remember(ui, "world.section.layers", &hdr);
    ui.add_space(4.0);

    if let Some(selected_layer) = layers.get(usize::from(active_layer)) {
        opacity_and_rename_row(app, ui, active_layer, selected_layer, can_edit, can_dispatch, &tokens);
        ui.add_space(4.0);
    }

    ui.spacing_mut().item_spacing.y = 2.0;

    // Fixed 8-layer stack displayed top-to-bottom (`layer_order.iter().rev()`).
    let mut action: Option<LayerRowAction> = None;
    for (rev_idx, &layer_id) in layer_order.iter().rev().enumerate() {
        let Some(layer) = layers.get(usize::from(layer_id)) else {
            continue;
        };
        let state = RowState {
            layer_id,
            stack_idx: LAYER_COUNT.saturating_sub(1).saturating_sub(rev_idx),
            is_active: layer_id == active_layer,
            is_hidden: layer_is_hidden(hidden_mask, layer_id),
            is_renaming: app.ui.world.renaming_layer.as_ref().is_some_and(|(id, _)| *id == layer_id),
            idle,
            can_edit,
            can_dispatch,
        };
        layer_row(app, ui, layer, state, &tokens, &mut action);
    }

    // Render active-layer lock/hidden notices and unhide chip below the fixed 8-layer stack
    // so toggling visibility never shifts layer rows vertically underneath the pointer (UI-17).
    let active_locked = layers.get(usize::from(active_layer)).is_some_and(|l| l.locked);
    let active_hidden = layer_is_hidden(hidden_mask, active_layer);
    below_stack_notices(app, ui, active_locked, active_hidden, hidden_mask, idle, &tokens);

    if let Some(act) = action {
        apply_action(app, ui.ctx(), act, can_dispatch);
    }
}

fn layer_is_hidden(hidden_mask: u8, layer_id: u8) -> bool {
    1u8.checked_shl(u32::from(layer_id)).is_some_and(|bit| (hidden_mask & bit) != 0)
}

fn opacity_and_rename_row(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    active_layer: u8,
    selected_layer: &WorldLayer,
    can_edit: bool,
    can_dispatch: bool,
    tokens: &Tokens,
) {
    let committed_opacity = selected_layer.opacity.clamp(0.0, 1.0);
    let shown_opacity = app.ui.world.layer_opacity_drag.filter(|(l, _)| *l == active_layer).map_or(committed_opacity, |(_, v)| v);
    let mut pct = (shown_opacity * 100.0).round();
    let mut commit_opacity: Option<f32> = None;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.spacing_mut().interact_size.x = 32.0;
        ui.spacing_mut().button_padding = vec2(5.0, 2.0);
        let op_label = ui.add(egui::Label::new(RichText::new("Opacity").size(11.0).color(tokens.text_dim)).selectable(false));
        let slider_resp = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = 48.0;
                ui.add_enabled(can_edit, egui::Slider::new(&mut pct, 0.0..=100.0).show_value(false)).labelled_by(op_label.id)
            })
            .inner;
        let drag_resp =
            ui.add_enabled(can_edit, egui::DragValue::new(&mut pct).range(0.0..=100.0).speed(1.0).max_decimals(0).suffix("%")).labelled_by(op_label.id);
        let dragging = slider_resp.dragged() || drag_resp.dragged();
        let stopped = slider_resp.drag_stopped() || drag_resp.drag_stopped();
        let changed = slider_resp.changed() || drag_resp.changed();
        let op_resp = slider_resp.union(drag_resp).on_hover_text("Shared layer opacity (visible to everyone)");
        remember(ui, "world.layer.opacity", &op_resp);

        let new_val = (pct / 100.0).clamp(0.0, 1.0);
        if dragging {
            app.ui.world.layer_opacity_drag = Some((active_layer, new_val));
        } else if stopped {
            let final_val = app.ui.world.layer_opacity_drag.take().map_or(new_val, |(_, v)| v);
            if (final_val - committed_opacity).abs() > 1e-4 {
                commit_opacity = Some(final_val);
            }
        } else if changed {
            app.ui.world.layer_opacity_drag = None;
            if (new_val - committed_opacity).abs() > 1e-4 {
                commit_opacity = Some(new_val);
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
        run(app, "komaphone.world.updateLayer", json!({ "layer": active_layer, "opacity": opacity }));
    }
}

#[derive(Clone, Copy)]
struct RowState {
    layer_id: u8,
    stack_idx: usize,
    is_active: bool,
    is_hidden: bool,
    is_renaming: bool,
    idle: bool,
    can_edit: bool,
    can_dispatch: bool,
}

fn layer_row(app: &mut PhotocraftApp, ui: &mut egui::Ui, layer: &WorldLayer, state: RowState, tokens: &Tokens, action: &mut Option<LayerRowAction>) {
    let layer_id = state.layer_id;
    ui.push_id(("world-layer-row", layer_id), |ui| {
        let row_w = ui.available_width().max(160.0);
        let (row_rect, _) = ui.allocate_exact_size(vec2(row_w, LAYER_ROW_HEIGHT), Sense::hover());
        if state.is_active {
            ui.painter().rect_filled(row_rect, CornerRadius::same(CHIP_RADIUS), tokens.accent_soft);
            ui.painter().rect_stroke(row_rect, CornerRadius::same(CHIP_RADIUS), Stroke::new(1.0, tokens.accent_border), StrokeKind::Inside);
        }

        let inner = row_rect.shrink2(vec2(2.0, 0.0));
        let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
        child.spacing_mut().item_spacing.x = 2.0;

        // 1. Personal Eye toggle (local view only).
        let eye_icon = if state.is_hidden { "eye-off" } else { "eye" };
        let eye_tint = if state.is_hidden { tokens.text_faint } else { tokens.text };
        let eye_resp = icon_action_button(&mut child, eye_icon, ICON_BUTTON_SIDE, 14.0, eye_tint, state.idle, "Hide/show on your screen only");
        remember(&child, &format!("world.layer.{layer_id}.eye"), &eye_resp);
        if eye_resp.clicked() && !app.ui.world.unfinished() {
            *action = Some(LayerRowAction::SetHidden { layer: layer_id, hidden: !state.is_hidden });
        }

        // 2. Right-aligned controls (Lock, Up, Down) + middle Name/Rename.
        child.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 1.0;

            let can_down = state.can_edit && state.stack_idx > 0;
            let down_tint = if can_down { tokens.text_dim } else { tokens.text_faint };
            let down_resp = icon_action_button(ui, "chevron-down", ICON_BUTTON_SIDE, 13.0, down_tint, can_down, "Move layer down (shared)");
            remember(ui, &format!("world.layer.{layer_id}.down"), &down_resp);
            if down_resp.clicked() && state.can_dispatch {
                *action = Some(LayerRowAction::Reorder { layer: layer_id, direction: "down" });
            }

            let can_up = state.can_edit && state.stack_idx + 1 < LAYER_COUNT;
            let up_tint = if can_up { tokens.text_dim } else { tokens.text_faint };
            let up_resp = icon_action_button(ui, "chevron-up", ICON_BUTTON_SIDE, 13.0, up_tint, can_up, "Move layer up (shared)");
            remember(ui, &format!("world.layer.{layer_id}.up"), &up_resp);
            if up_resp.clicked() && state.can_dispatch {
                *action = Some(LayerRowAction::Reorder { layer: layer_id, direction: "up" });
            }

            let lock_icon = if layer.locked { "lock" } else { "lock-open" };
            let lock_tint = if layer.locked { tokens.warning } else { tokens.text_faint };
            let lock_resp = icon_action_button(ui, lock_icon, ICON_BUTTON_SIDE, 13.0, lock_tint, state.can_edit, "Lock layer for everyone");
            remember(ui, &format!("world.layer.{layer_id}.lock"), &lock_resp);
            if lock_resp.clicked() && state.can_dispatch {
                *action = Some(LayerRowAction::SetLocked { layer: layer_id, locked: !layer.locked });
            }

            let pct_shown = (layer.opacity.clamp(0.0, 1.0) * 100.0).round() as u32;
            if pct_shown < 100 {
                ui.add(egui::Label::new(RichText::new(format!("{pct_shown}%")).size(10.0).color(tokens.text_faint)).selectable(false));
            }

            layer_row_name(app, ui, layer, state, pct_shown, tokens, action);
        });
    });
}

fn layer_row_name(
    app: &mut PhotocraftApp,
    ui: &mut egui::Ui,
    layer: &WorldLayer,
    state: RowState,
    pct_shown: u32,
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
    let text_color = if state.is_hidden {
        tokens.text_faint
    } else if state.is_active {
        tokens.text
    } else {
        tokens.text_dim
    };
    let font = if state.is_active { crate::theme::semibold(12.0) } else { FontId::proportional(12.0) };
    let galley = crate::tab_strip::elided(ui, &layer.name, font, text_color, (name_w - 6.0).max(8.0));
    ui.painter().galley(pos2(label_rect.left() + 4.0, label_rect.center().y - galley.size().y * 0.5), galley, text_color);

    let tip = format!(
        "{} · {pct_shown}%{}{}\nClick to select · Double-click to rename",
        layer.name,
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

fn below_stack_notices(app: &mut PhotocraftApp, ui: &mut egui::Ui, active_locked: bool, active_hidden: bool, hidden_mask: u8, idle: bool, tokens: &Tokens) {
    if active_locked {
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new("Layer is locked").color(tokens.warning).size(11.5)).selectable(false));
    } else if active_hidden {
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new("This layer is hidden in your view").color(tokens.warning).size(11.5)).selectable(false));
    }

    if hidden_mask == 0 {
        forget_rect(ui.ctx(), "world.hiddenLayersBadge");
        return;
    }

    ui.add_space(4.0);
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
    }
}

fn apply_action(app: &mut PhotocraftApp, ctx: &egui::Context, action: LayerRowAction, can_dispatch: bool) {
    match action {
        LayerRowAction::Select { layer } => {
            run(app, "komaphone.world.setActiveLayer", json!({ "layer": layer }));
        }
        LayerRowAction::SetHidden { layer, hidden } => {
            run(app, "komaphone.world.setLayerHidden", json!({ "layer": layer, "hidden": hidden }));
        }
        LayerRowAction::SetLocked { layer, locked } => {
            run(app, "komaphone.world.updateLayer", json!({ "layer": layer, "locked": locked }));
        }
        LayerRowAction::Reorder { layer, direction } => {
            run(app, "komaphone.world.reorderLayers", json!({ "layer": layer, "direction": direction }));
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
                run(app, "komaphone.world.updateLayer", json!({ "layer": layer, "name": trimmed }));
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
    if enabled && resp.is_pointer_button_down_on() {
        ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.pressed);
    } else if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(CHIP_RADIUS), tokens.hover);
    }
    let final_tint = if enabled { tint } else { tokens.text_faint };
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
