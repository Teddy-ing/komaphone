//! Compact 8-layer stack panel for Shared Canvases.
//!
//! All durable layer edits (`updateLayer`, `reorderLayers`) and viewer preferences
//! (`setActiveLayer`, `setLayerHidden`) go through the engine command seam.
use super::{PhotocraftApp, Tokens, json, remember, reviewing, run};
use crate::icons;
use egui::{Sense, vec2};
use photocraft_engine::scene::shared::LAYER_COUNT;

const MAX_LAYER_NAME_BYTES: usize = 96;

pub(super) fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui, idle: bool) {
    let Some((active_layer, hidden_mask, layers, layer_order)) = app
        .session
        .worlds
        .active
        .as_ref()
        .map(|active| (active.viewer.active_layer, active.viewer.hidden_layers, active.display.layers.clone(), active.display.layer_order))
    else {
        return;
    };

    if app.ui.world.layer_opacity_drag.is_some_and(|(l, _)| l != active_layer) {
        app.ui.world.layer_opacity_drag = None;
    }

    let tokens = Tokens::get(ui.ctx());
    let can_edit = idle && !reviewing(app);
    let can_dispatch = !app.ui.world.unfinished() && !reviewing(app);

    let section = egui::CollapsingHeader::new("Layers").id_salt("world-layers-section").default_open(true).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 1.0;

        // Selected-layer shared opacity slider + inline rename trigger.
        if let Some(selected_layer) = layers.get(usize::from(active_layer)) {
            let committed_opacity = selected_layer.opacity.clamp(0.0, 1.0);
            let shown_opacity = app.ui.world.layer_opacity_drag.filter(|(l, _)| *l == active_layer).map_or(committed_opacity, |(_, v)| v);
            let mut pct = (shown_opacity * 100.0).round();
            let mut commit_opacity: Option<f32> = None;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                ui.spacing_mut().interact_size.x = 32.0;
                ui.spacing_mut().button_padding.x = 4.0;
                let op_label = ui.add(egui::Label::new(egui::RichText::new("Opacity").size(11.0).color(tokens.text_dim)).selectable(false));
                let slider_resp = ui
                    .scope(|ui| {
                        ui.spacing_mut().slider_width = 50.0;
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

                let rename_btn =
                    ui.add_enabled(can_edit, egui::Button::new(egui::RichText::new("Rename").size(11.0))).on_hover_text("Rename the active layer for everyone");
                remember(ui, "world.layer.rename", &rename_btn);
                if rename_btn.clicked() && can_dispatch {
                    start_rename(app, ui.ctx(), active_layer, &selected_layer.name);
                }
            });

            if let Some(opacity) = commit_opacity
                && can_dispatch
            {
                run(app, "komaphone.world.updateLayer", json!({ "layer": active_layer, "opacity": opacity }));
            }
        }

        // Fixed 8-layer stack displayed top-to-bottom (`layer_order.iter().rev()`).
        let mut action: Option<LayerRowAction> = None;
        for (rev_idx, &layer_id) in layer_order.iter().rev().enumerate() {
            let Some(layer) = layers.get(usize::from(layer_id)) else {
                continue;
            };
            let stack_idx = LAYER_COUNT.saturating_sub(1).saturating_sub(rev_idx);
            let is_active = layer_id == active_layer;
            let is_hidden = (hidden_mask & (1u8 << layer_id)) != 0;
            let is_renaming = app.ui.world.renaming_layer.as_ref().is_some_and(|(id, _)| *id == layer_id);

            ui.push_id(("world-layer-row", layer_id), |ui| {
                let row_w = ui.available_width().max(160.0);
                let row_h = 19.0;
                let (row_rect, _) = ui.allocate_exact_size(vec2(row_w, row_h), Sense::hover());
                if is_active {
                    ui.painter().rect_filled(row_rect, tokens.radius_sm, tokens.accent_soft);
                }

                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(row_rect).layout(egui::Layout::left_to_right(egui::Align::Center)));
                child.spacing_mut().item_spacing.x = 2.0;

                // 1. Personal Eye toggle (local view only).
                let eye_icon = if is_hidden { "eye-off" } else { "eye" };
                let eye_resp = icon_action_button(
                    &mut child,
                    eye_icon,
                    20.0,
                    13.0,
                    if is_hidden { tokens.text_faint } else { tokens.text },
                    idle,
                    "Hide/show on your screen only",
                );
                remember(&child, &format!("world.layer.{layer_id}.eye"), &eye_resp);
                if eye_resp.clicked() && !app.ui.world.unfinished() {
                    action = Some(LayerRowAction::SetHidden { layer: layer_id, hidden: !is_hidden });
                }

                // 2. Right-aligned controls (Lock, Up, Down) + middle Name/Rename.
                child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 1.0;

                    let can_down = can_edit && stack_idx > 0;
                    let down_resp = icon_action_button(
                        ui,
                        "chevron-down",
                        18.0,
                        12.0,
                        if can_down { tokens.text_dim } else { tokens.text_faint },
                        can_down,
                        "Move layer down (shared)",
                    );
                    remember(ui, &format!("world.layer.{layer_id}.down"), &down_resp);
                    if down_resp.clicked() && can_dispatch {
                        action = Some(LayerRowAction::Reorder { layer: layer_id, direction: "down" });
                    }

                    let can_up = can_edit && stack_idx + 1 < LAYER_COUNT;
                    let up_resp = icon_action_button(
                        ui,
                        "chevron-up",
                        18.0,
                        12.0,
                        if can_up { tokens.text_dim } else { tokens.text_faint },
                        can_up,
                        "Move layer up (shared)",
                    );
                    remember(ui, &format!("world.layer.{layer_id}.up"), &up_resp);
                    if up_resp.clicked() && can_dispatch {
                        action = Some(LayerRowAction::Reorder { layer: layer_id, direction: "up" });
                    }

                    let lock_icon = if layer.locked { "lock" } else { "lock-open" };
                    let lock_tint = if layer.locked { tokens.warning } else { tokens.text_faint };
                    let lock_resp = icon_action_button(ui, lock_icon, 20.0, 12.0, lock_tint, can_edit, "Lock layer for everyone");
                    remember(ui, &format!("world.layer.{layer_id}.lock"), &lock_resp);
                    if lock_resp.clicked() && can_dispatch {
                        action = Some(LayerRowAction::SetLocked { layer: layer_id, locked: !layer.locked });
                    }

                    let pct_shown = (layer.opacity.clamp(0.0, 1.0) * 100.0).round() as u32;
                    if pct_shown < 100 {
                        ui.add(egui::Label::new(egui::RichText::new(format!("{pct_shown}%")).size(10.5).color(tokens.text_faint)).selectable(false));
                    }

                    let name_w = ui.available_width().max(40.0);
                    if is_renaming {
                        if let Some((_, buf)) = app.ui.world.renaming_layer.as_mut() {
                            let edit_resp =
                                ui.add_sized(vec2(name_w, 20.0), egui::TextEdit::singleline(buf).char_limit(MAX_LAYER_NAME_BYTES).hint_text("Layer name"));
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
                                action = Some(LayerRowAction::CancelRename);
                            } else if enter || (!needs_focus && edit_resp.lost_focus()) {
                                action = Some(LayerRowAction::CommitRename { layer: layer_id, name: buf.clone(), previous: layer.name.clone() });
                            }
                        }
                    } else {
                        let (label_rect, select_resp) = ui.allocate_exact_size(vec2(name_w, row_h), Sense::click());
                        if select_resp.hovered() && !is_active {
                            ui.painter().rect_filled(label_rect, tokens.radius_sm, tokens.hover);
                        }
                        let text_color = if is_hidden {
                            tokens.text_faint
                        } else if is_active {
                            tokens.text
                        } else {
                            tokens.text_dim
                        };
                        let font = if is_active { crate::theme::semibold(12.0) } else { egui::FontId::proportional(12.0) };
                        let mut job = egui::text::LayoutJob::simple_singleline(layer.name.clone(), font, text_color);
                        job.wrap = egui::text::TextWrapping::truncate_at_width((name_w - 6.0).max(8.0));
                        let galley = ui.painter().layout_job(job);
                        ui.painter().galley(egui::pos2(label_rect.left() + 4.0, label_rect.center().y - galley.size().y * 0.5), galley, text_color);

                        let tip = format!(
                            "{} · {pct_shown}%{}{}\nClick to select · Double-click to rename",
                            layer.name,
                            if layer.locked { " · Locked" } else { "" },
                            if is_hidden { " · Hidden locally" } else { "" }
                        );
                        let select_resp = select_resp.on_hover_text(tip);
                        remember(ui, &format!("world.layer.{layer_id}.select"), &select_resp);
                        if select_resp.double_clicked() && can_dispatch {
                            action = Some(LayerRowAction::StartRename { layer: layer_id, current: layer.name.clone() });
                        } else if select_resp.clicked() && idle && !app.ui.world.unfinished() {
                            action = Some(LayerRowAction::Select { layer: layer_id });
                        }
                    }
                });
            });
        }

        // Render active-layer lock/hidden notices below the fixed 8-layer stack so toggling
        // visibility never shifts layer rows vertically underneath the pointer.
        let active_locked = layers.get(usize::from(active_layer)).is_some_and(|l| l.locked);
        let active_hidden = (hidden_mask & (1u8 << active_layer)) != 0;
        if active_locked {
            ui.add_space(2.0);
            ui.add(egui::Label::new(egui::RichText::new("Layer is locked").color(tokens.warning).size(11.5)).selectable(false));
        } else if active_hidden {
            ui.add_space(2.0);
            ui.add(egui::Label::new(egui::RichText::new("This layer is hidden in your view").color(tokens.warning).size(11.5)).selectable(false));
        }

        if let Some(act) = action {
            match act {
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
                    start_rename(app, ui.ctx(), layer, &current);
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
    });
    remember(ui, "world.section.layers", &section.header_response);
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
    let (rect, resp) = ui.allocate_exact_size(vec2(box_side, 20.0), sense);
    if enabled && resp.hovered() {
        ui.painter().rect_filled(rect, tokens.radius_sm, tokens.hover);
    }
    let final_tint = if enabled { tint } else { tokens.text_faint };
    icons::paint(ui, rect, icon_name, icon_size, final_tint);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, tooltip));
    resp.on_hover_text(tooltip)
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
