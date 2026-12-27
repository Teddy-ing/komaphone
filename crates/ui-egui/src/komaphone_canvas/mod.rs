//! Single-user continuous canvas workspace. Scene mutations cross the engine command
//! seam; this module keeps only controls, pointer gestures and presentation state.

pub use crate::komaphone_stroke_draft::CanvasFrameSample;
use crate::komaphone_stroke_draft::{DraftStroke, record_frame_sample};
use crate::{PhotocraftApp, theme::Tokens};
use egui::{Color32, Pos2, Sense};
use photocraft_engine::scene::{self, Camera, CanvasId, Stroke, Viewport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;

mod input;
#[cfg(test)]
mod tests;

pub(crate) use input::{can_retry_retained, retry_retained};
use input::{commit, pointer};

/// The K5 drawing plane is opaque white artwork, independent of the shell theme.
/// Transparent layers and imported/remixed scene assets belong to later world work.
const PAPER: Color32 = Color32::WHITE;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CanvasUi {
    pub open: bool,
    pub name: String,
    pub rename: String,
    pub bookmark_name: String,
    pub brush_width: f64,
    pub color: [f32; 4],
    pub erase: bool,
    pub pan: bool,
    pub lock_width: bool,
    pub render_ms: f64,
    pub drawn_paths: usize,
    pub drawn_points: usize,
    #[serde(skip_deserializing)]
    pub close_prompt: bool,
    #[serde(skip)]
    pub(crate) close_approval: Option<crate::discard_ui::canvas_close::Approval>,
    #[serde(skip)]
    pub message: Option<String>,
    #[serde(skip)]
    pub frame_samples: VecDeque<CanvasFrameSample>,
    #[serde(skip)]
    previous_frame_time: Option<f64>,
    #[serde(skip)]
    pub(super) selected: Option<CanvasId>,
    #[serde(skip)]
    pub(super) locked_width: Option<WidthLock>,
    #[serde(skip)]
    pub(super) gesture: Option<Gesture>,
    #[serde(skip)]
    pub(super) unsaved_stroke: Option<DraftStroke>,
    #[serde(skip)]
    pub(super) dismiss_pointer: Option<egui::PointerButton>,
    #[serde(skip)]
    pub(super) popup_open_at_frame_start: bool,
}

impl Default for CanvasUi {
    fn default() -> Self {
        Self {
            open: false,
            name: "My canvas".into(),
            rename: String::new(),
            bookmark_name: "A detail".into(),
            brush_width: 5.0,
            color: [0.08, 0.12, 0.18, 1.0],
            erase: false,
            pan: false,
            lock_width: false,
            render_ms: 0.0,
            drawn_paths: 0,
            drawn_points: 0,
            close_prompt: false,
            close_approval: None,
            message: None,
            frame_samples: VecDeque::new(),
            previous_frame_time: None,
            selected: None,
            locked_width: None,
            gesture: None,
            unsaved_stroke: None,
            dismiss_pointer: None,
            popup_open_at_frame_start: false,
        }
    }
}

impl CanvasUi {
    pub(crate) fn has_uncommitted_drawing(&self) -> bool {
        self.unsaved_stroke.is_some() || matches!(self.gesture, Some(Gesture::Draw(_)))
    }

    pub(crate) fn prepare_close(&mut self) {
        if matches!(self.gesture, Some(Gesture::Pan { .. })) {
            self.gesture = None;
        } else {
            self.cancel_gesture_for_switch();
        }
        if self.has_uncommitted_drawing() {
            self.message = Some("An unfinished canvas stroke is still unsaved. Retry saving it on its canvas before closing.".into());
        }
    }

    pub(crate) fn drawing_snapshot(&self) -> DrawingSnapshot {
        DrawingSnapshot { gesture: self.gesture.clone(), unsaved: self.unsaved_stroke.clone() }
    }

    /// Keep an interrupted drawing available for explicit recovery on its canvas.
    pub(crate) fn cancel_gesture_for_switch(&mut self) {
        match self.gesture.take() {
            Some(Gesture::Draw(draft)) => {
                if self.unsaved_stroke.is_none() {
                    self.unsaved_stroke = Some(draft);
                } else {
                    // Supported input cannot start a second gesture while a draft
                    // awaits saving. Preserve both slots even in an inconsistent
                    // restored/test state; retrying the first promotes this one.
                    self.gesture = Some(Gesture::Draw(draft));
                }
                self.message = Some("Canvas changed during drawing. The unfinished stroke is retained; return to its canvas to save it.".into());
            }
            Some(Gesture::Pan { .. }) => {
                self.message = Some("Canvas changed during panning; the previous gesture was cancelled.".into());
            }
            None => {}
        }
    }

    /// Retain a bounded measurement ring without persisting transient timings.
    pub fn record_frame(&mut self, frame: u64, cpu_ms: f64, at_seconds: f64) {
        record_frame_sample(&mut self.frame_samples, &mut self.previous_frame_time, frame, cpu_ms, at_seconds);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct WidthLock {
    pub(super) depth: u8,
    pub(super) local: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DrawingSnapshot {
    pub(super) gesture: Option<Gesture>,
    unsaved: Option<DraftStroke>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Gesture {
    Draw(DraftStroke),
    Pan { camera: Camera, start: [f64; 2], button: egui::PointerButton },
}

pub(super) fn run(app: &mut PhotocraftApp, command: &str, params: Value) -> bool {
    match app.run(command, params) {
        Ok(_) => {
            app.ui.canvas.message = None;
            true
        }
        Err(error) => {
            set_error(app, error);
            false
        }
    }
}

pub(super) fn set_error(app: &mut PhotocraftApp, error: String) {
    app.ui.status = error.clone();
    app.ui.canvas.message = Some(error);
}

fn remember(ui: &egui::Ui, id: &str, response: &egui::Response) {
    crate::komaphone_workspace::remember(ui, id, response);
}

fn button(app: &mut PhotocraftApp, ui: &mut egui::Ui, label: &str, command: &str, params: Value, enabled: bool) {
    let response = ui.add_enabled(enabled && app.session.is_enabled(command), egui::Button::new(label));
    remember(ui, command, &response);
    if response.clicked() {
        run(app, command, params);
    }
}

pub fn open(app: &mut PhotocraftApp) {
    if app.ui.transform.is_some() || app.ui.cam_transform.is_some() || app.ui.type_transform.is_some() || app.ui.symmetry_transform.is_some() {
        set_error(app, "Finish or cancel the current editor transform before opening Canvases.".into());
        return;
    }
    if let Some(drag) = app.drag.take() {
        crate::canvas::finish_gesture(app, drag);
    }
    crate::type_tool::commit(app);
    app.ui.canvas.open = true;
    app.ui.gallery.open = false;
    app.ui.rooms.open = false;
    app.ui.komaphone.home_open = false;
    if !app.session.canvases.busy() {
        run(app, "komaphone.canvas.list", json!({}));
    }
}

/// Own the whole Komaphone central workspace while open, including its controls.
/// The caller must not draw finite-document chrome or process its shortcuts here.
pub fn show(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if app.ui.canvas.close_prompt {
        ui.disable();
    }
    sync_active(app);
    app.ui.canvas.popup_open_at_frame_start = egui::Popup::is_any_open(ui.ctx());
    let tokens = Tokens::get(ui.ctx());
    let (caption_left, caption_right) = crate::titlebar::reserved(app, ui.ctx());
    egui::Panel::top("komaphone-canvas-heading")
        .exact_size(crate::titlebar::bar_height(app, ui.ctx(), 42.0))
        .frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(egui::Margin::symmetric(10, 0)))
        .show(ui, |ui| {
            let full = ui.max_rect();
            ui.painter().hline(full.x_range(), full.bottom() - 0.5, egui::Stroke::new(1.0, tokens.separator));
            let left_end = ui
                .horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add_space(caption_left);
                    let home_btn = crate::komaphone_workspace::home_back_button(ui, !app.ui.canvas.has_uncommitted_drawing())
                        .on_hover_text("Return to Komaphone Home without closing open drawings");
                    remember(ui, "canvas.home", &home_btn);
                    if home_btn.clicked() {
                        crate::komaphone_workspace::open_home(app);
                    }
                    ui.strong("Komaphone · Local Infinite Canvases");
                    let response = ui
                        .add_enabled(app.ui.canvas.gesture.is_none() && app.ui.canvas.unsaved_stroke.is_none(), egui::Button::new("Solo Drawing"))
                        .on_hover_text("Return to Solo Drawing with open drawings");
                    remember(ui, "canvas.return", &response);
                    remember(ui, "workspace.workroom", &response);
                    if response.clicked() {
                        crate::komaphone_workspace::open_workroom(app);
                    }
                    ui.separator();
                    ui.label(egui::RichText::new("Local only").color(tokens.text_dim));
                    let response = ui.add_enabled(!app.ui.canvas.has_uncommitted_drawing(), egui::Button::new("Shared Canvases"));
                    remember(ui, "canvas.shared", &response);
                    if response.clicked() {
                        if app.session.worlds.connected() {
                            app.ui.komaphone.home_open = false;
                            crate::komaphone_world::open(app);
                        } else {
                            crate::komaphone_account::open_sign_in_gate(app, Some(crate::komaphone_account::PostSignInTarget::SharedCanvases), None);
                        }
                    }
                    ui.cursor().left()
                })
                .inner;
            let right_edge = if caption_right > 0.0 { full.right() - caption_right - 8.0 } else { full.right() };
            let right_rect = egui::Rect::from_min_max(egui::pos2(left_end.min(right_edge), full.top()), egui::pos2(right_edge, full.bottom()));
            let mut right_ui = ui.new_child(egui::UiBuilder::new().max_rect(right_rect).layout(egui::Layout::right_to_left(egui::Align::Center)));
            right_ui.spacing_mut().item_spacing.x = 6.0;
            crate::komaphone_account::pill(app, &mut right_ui);
            let right_start = right_ui.cursor().right();
            let drag_l = (left_end + 4.0).min(right_start);
            let drag_r = (right_start - 4.0).max(drag_l);
            let drag_rect = egui::Rect::from_x_y_ranges(drag_l..=drag_r, full.y_range());
            ui.ctx().data_mut(|data| data.insert_temp(crate::titlebar::modal_drag_area_id(), drag_rect));
            if drag_rect.width() > 4.0 {
                let response = ui.interact(drag_rect, egui::Id::unique("komaphone-canvas-drag"), Sense::click_and_drag());
                if response.drag_started() && app.custom_titlebar {
                    crate::titlebar::start_os_move(ui.ctx());
                }
                if response.double_clicked() && app.custom_titlebar {
                    let maximized = ui.ctx().input(|input| input.viewport().maximized.unwrap_or(false));
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
            }
            if app.custom_titlebar {
                crate::titlebar::caption_buttons(app, ui, full);
            }
        });
    toolbar(app, ui);
    egui::Panel::bottom("komaphone-canvas-status").exact_size(64.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(5)).show(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some(camera) = &app.session.canvases.camera {
                let scale = crate::komaphone_workspace::deep_canvas_scale_label(camera);
                let zoom_resp = ui.label(egui::RichText::new(&scale).size(12.0));
                remember(ui, "canvas.zoom", &zoom_resp);
                let dim_resp = ui
                    .label(egui::RichText::new(crate::komaphone_workspace::UNBOUNDED_CANVAS_LABEL).color(tokens.text_dim).size(12.0))
                    .on_hover_text("Deep-zoom canvas without fixed pixel dimensions");
                remember(ui, "canvas.dimensions", &dim_resp);
                ui.separator();
            }
            let status_text = if app.ui.canvas.unsaved_stroke.is_some() {
                "Unsaved stroke · retry to save it".into()
            } else if matches!(app.ui.canvas.gesture, Some(Gesture::Draw(_))) {
                "Drawing · stroke in progress".into()
            } else {
                app.session.canvases.status_text()
            };
            ui.add(egui::Label::new(&status_text).truncate()).on_hover_text(&status_text);
            if app.session.canvases.error.is_some() {
                button(app, ui, "Retry save", "komaphone.canvas.retry", json!({}), true);
            }
        });
        if let Some(error) = app.session.canvases.error.as_ref().or(app.ui.canvas.message.as_ref()) {
            ui.add(egui::Label::new(egui::RichText::new(error).color(tokens.danger)).truncate()).on_hover_text(error);
        } else if let Some(notice) = &app.session.canvases.notice {
            ui.add(egui::Label::new(egui::RichText::new(notice).color(tokens.warning)).truncate()).on_hover_text(notice);
        } else {
            ui.add(egui::Label::new(egui::RichText::new("Wheel: zoom at pointer · Middle drag or Space: pan").color(tokens.text_dim)).truncate());
        }
    });
    sidebar(app, ui);
    egui::CentralPanel::default().frame(egui::Frame::NONE.fill(tokens.canvas)).show(ui, |ui| {
        if !app.session.canvases.available() {
            ui.centered_and_justified(|ui| {
                ui.label("Local canvas storage is unavailable. Reopen the Windows app with a writable local data folder.");
            });
        } else if app.session.canvases.camera.is_some() {
            drawing_area(app, ui);
        } else {
            ui.centered_and_justified(|ui| {
                ui.label("Create a canvas or choose one from the list. Pan, zoom and draw directly at each new scale.");
            });
        }
    });
}

fn sync_active(app: &mut PhotocraftApp) {
    let active = app.session.canvases.active.as_ref();
    let id = active.map(|info| info.id);
    if app.ui.canvas.selected != id {
        app.ui.canvas.selected = id;
        app.ui.canvas.rename = active.map_or_else(String::new, |info| info.name.clone());
        // A stale pointer may never finish in a different canvas. Preserve its
        // unfinished drawing for recovery instead of treating it as a saved edit.
        app.ui.canvas.cancel_gesture_for_switch();
        app.ui.canvas.locked_width = None;
        app.ui.canvas.lock_width = false;
        app.ui.canvas.frame_samples.clear();
        app.ui.canvas.previous_frame_time = None;
    }
}

fn sidebar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    egui::Panel::left("komaphone-canvas-list").exact_size(238.0).frame(egui::Frame::NONE.fill(tokens.card).inner_margin(10)).show(ui, |ui| {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("Your canvases");
            ui.label(egui::RichText::new("Private on this computer").color(tokens.text_dim));
            let name_label = ui.label("New canvas name");
            let response = ui.text_edit_singleline(&mut app.ui.canvas.name).labelled_by(name_label.id);
            remember(ui, "canvas.name", &response);
            let idle = !app.session.canvases.busy() && app.ui.canvas.gesture.is_none() && app.ui.canvas.unsaved_stroke.is_none();
            button(app, ui, "Create canvas", "komaphone.canvas.create", json!({"name":app.ui.canvas.name}), idle);
            ui.separator();
            for item in app.session.canvases.items.clone() {
                let selected = app.session.canvases.active.as_ref().is_some_and(|active| active.id == item.id);
                ui.push_id(item.id.as_str(), |ui| {
                    let response = ui.add_enabled(idle, egui::Button::new(&item.name).selected(selected));
                    remember(ui, &format!("canvas.open.{}", item.id.as_str()), &response);
                    if response.clicked() {
                        run(app, "komaphone.canvas.open", json!({"canvas":item.id}));
                    }
                    if item.updated_at.trim().is_empty() {
                        ui.small(format!("{} strokes · {}", item.stroke_count, item.id.as_str().get(..6).unwrap_or_default()));
                    } else {
                        let updated = crate::komaphone_time::format_compact(&item.updated_at);
                        let resp = ui.small(format!("{} strokes · {}", item.stroke_count, updated.display));
                        if let Some(tooltip) = &updated.tooltip {
                            resp.on_hover_text(tooltip);
                        }
                    }
                });
            }
            let Some(active) = app.session.canvases.active.clone() else { return };
            ui.separator();
            let rename_label = ui.label("Canvas name");
            let response = ui.text_edit_singleline(&mut app.ui.canvas.rename).labelled_by(rename_label.id);
            remember(ui, "canvas.rename", &response);
            button(app, ui, "Rename", "komaphone.canvas.rename", json!({"canvas":active.id,"name":app.ui.canvas.rename}), idle);
            ui.separator();
            ui.heading("Bookmarks");
            let bookmark_label = ui.label("Bookmark name");
            let response = ui.text_edit_singleline(&mut app.ui.canvas.bookmark_name).labelled_by(bookmark_label.id);
            remember(ui, "canvas.bookmarkName", &response);
            button(app, ui, "Save this view", "komaphone.canvas.bookmark", json!({"name":app.ui.canvas.bookmark_name}), idle);
            for (index, bookmark) in active.bookmarks.iter().enumerate() {
                ui.push_id(index, |ui| {
                    ui.label(&bookmark.name);
                    ui.horizontal(|ui| {
                        let response = ui.add_enabled(app.ui.canvas.gesture.is_none(), egui::Button::new("Go"));
                        remember(ui, &format!("canvas.bookmark.{index}.go"), &response);
                        if response.clicked() {
                            run(app, "komaphone.canvas.go", json!({"name":bookmark.name,"animate":false}));
                        }
                        let response = ui.add_enabled(app.ui.canvas.gesture.is_none(), egui::Button::new("Auto zoom"));
                        remember(ui, &format!("canvas.bookmark.{index}.play"), &response);
                        if response.clicked() {
                            run(app, "komaphone.canvas.go", json!({"name":bookmark.name,"animate":true}));
                        }
                    });
                });
            }
            ui.horizontal_wrapped(|ui| {
                for (label, state) in [("Pause", "pause"), ("Resume", "resume"), ("Cancel", "cancel")] {
                    let available = app.session.canvases.flight.as_ref().is_some_and(|flight| match state {
                        "pause" => !flight.paused,
                        "resume" => flight.paused,
                        _ => true,
                    });
                    let response = ui.add_enabled(available, egui::Button::new(label));
                    remember(ui, &format!("canvas.flight.{state}"), &response);
                    if response.clicked() {
                        run(app, "komaphone.canvas.flight", json!({"state":state}));
                    }
                }
            });
            if let Some(notice) = &app.session.canvases.notice {
                ui.label(notice);
            }
            ui.add_space(8.0);
            ui.small("Local canvases use opaque colors and stay on this computer.");
            ui.collapsing("Account link", |ui| {
                ui.label("Link this computer’s local canvas ownership to your connected profile. The original drawings and their IDs stay intact.");
                let busy = app.session.canvases.link.busy;
                let linked = app.session.canvases.link.binding.as_ref().is_some_and(|binding| binding.active);
                if linked {
                    ui.label("Local ownership is linked to a profile.");
                }
                button(app, ui, "Link to current profile", "komaphone.canvas.link", json!({}), !busy && app.session.worlds.connected());
                button(app, ui, "Undo account link", "komaphone.canvas.link.rollback", json!({}), !busy && linked && app.session.worlds.connected());
                if busy {
                    ui.label("Checking ownership and saving a recovery backup…");
                }
                if let Some(error) = &app.session.canvases.link.error {
                    ui.colored_label(tokens.danger, error);
                }
            });
        });
    });
}

fn toolbar(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let tokens = Tokens::get(ui.ctx());
    egui::Panel::top("komaphone-canvas-tools").exact_size(42.0).frame(egui::Frame::NONE.fill(tokens.chrome).inner_margin(6)).show(ui, |ui| {
        egui::ScrollArea::horizontal().id_salt("canvas-tools-scroll").show(ui, |ui| {
            ui.horizontal(|ui| {
                for (name, erase, pan) in [("Brush", false, false), ("Eraser", true, false), ("Pan", false, true)] {
                    let response = ui.selectable_label(app.ui.canvas.erase == erase && app.ui.canvas.pan == pan, name);
                    remember(ui, &format!("canvas.tool.{}", name.to_ascii_lowercase()), &response);
                    if response.clicked() && app.ui.canvas.gesture.is_none() {
                        app.ui.canvas.erase = erase;
                        app.ui.canvas.pan = pan;
                    }
                }
                ui.separator();
                let response = ui.add(egui::DragValue::new(&mut app.ui.canvas.brush_width).range(1.0..=128.0).speed(0.5).suffix(" px"));
                remember(ui, "canvas.width", &response);
                let width_changed = response.changed();
                let response = ui
                    .checkbox(&mut app.ui.canvas.lock_width, "Lock thickness")
                    .on_hover_text("Keep this stroke thickness in canvas coordinates while zooming. Unlocked strokes begin at the selected screen width.");
                remember(ui, "canvas.lockWidth", &response);
                if (response.changed() || width_changed)
                    && let Some(camera) = &app.session.canvases.camera
                {
                    app.ui.canvas.locked_width =
                        app.ui.canvas.lock_width.then_some(WidthLock { depth: camera.region.depth, local: app.ui.canvas.brush_width / camera.zoom });
                }
                let mut opaque = [
                    (app.ui.canvas.color[0] * 255.0).round() as u8,
                    (app.ui.canvas.color[1] * 255.0).round() as u8,
                    (app.ui.canvas.color[2] * 255.0).round() as u8,
                ];
                let response = ui.color_edit_button_srgb(&mut opaque);
                remember(ui, "canvas.color", &response);
                if response.changed() {
                    app.ui.canvas.color = [f32::from(opaque[0]) / 255.0, f32::from(opaque[1]) / 255.0, f32::from(opaque[2]) / 255.0, 1.0];
                }
                let idle = !app.session.canvases.busy() && app.ui.canvas.gesture.is_none() && app.ui.canvas.unsaved_stroke.is_none();
                button(app, ui, "Undo", "komaphone.canvas.undo", json!({}), idle);
                button(app, ui, "Redo", "komaphone.canvas.redo", json!({}), idle);
                button(app, ui, "Home", "komaphone.canvas.home", json!({}), app.ui.canvas.gesture.is_none());
            });
        });
    });
}

/// Called instead of finite-editor shortcut dispatch while this workspace owns input.
pub fn shortcuts(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if app.ui.canvas.close_prompt {
        return;
    }
    if !app.ui.canvas.open || ctx.text_edit_focused() || !app.ui.dialogs.is_empty() || crate::widgets::dropdown_list_open(ctx) || egui::Popup::is_any_open(ctx)
    {
        return;
    }
    if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        app.ui.canvas.gesture = None;
        run(app, "komaphone.canvas.flight", json!({"state":"cancel"}));
    }
    if app.ui.canvas.gesture.is_none() && app.ui.canvas.unsaved_stroke.is_none() {
        for (mods, key, command) in [
            (egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::Z, "komaphone.canvas.redo"),
            (egui::Modifiers::COMMAND, egui::Key::Z, "komaphone.canvas.undo"),
            (egui::Modifiers::COMMAND, egui::Key::Y, "komaphone.canvas.redo"),
            (egui::Modifiers::NONE, egui::Key::Home, "komaphone.canvas.home"),
        ] {
            if ctx.input_mut(|input| input.consume_key(mods, key)) {
                run(app, command, json!({}));
            }
        }
    }
}

fn drawing_area(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if let Some(draft) = app.ui.canvas.unsaved_stroke.clone() {
        ui.horizontal(|ui| {
            ui.colored_label(Tokens::get(ui.ctx()).danger, "This stroke is not saved. Its drawing is retained here.");
            if app.session.canvases.active.as_ref().is_some_and(|active| active.id == draft.viewport.camera.canvas) {
                let response = ui.button("Retry stroke");
                remember(ui, "canvas.retryStroke", &response);
                if response.clicked() && commit(app, &draft) {
                    app.ui.canvas.unsaved_stroke = None;
                    app.ui.canvas.cancel_gesture_for_switch();
                }
            } else {
                let response = ui.add_enabled(!app.session.canvases.busy(), egui::Button::new("Return to its canvas"));
                remember(ui, "canvas.recoverStroke", &response);
                if response.clicked() {
                    run(app, "komaphone.canvas.open", json!({"canvas":draft.viewport.camera.canvas}));
                }
            }
        });
    }
    let (rect, response) = ui.allocate_exact_size(ui.available_size().max(egui::vec2(1.0, 1.0)), Sense::click_and_drag());
    remember(ui, "canvas.drawing", &response);
    let width = (rect.width().floor() as u32).clamp(1, scene::MAX_VIEW_SIDE);
    let height = (rect.height().floor() as u32).clamp(1, scene::MAX_VIEW_SIDE);
    app.session.set_canvas_viewport(width, height);
    let Some(camera) = app.session.canvases.camera.clone() else { return };
    let viewport = Viewport { camera, width, height };
    pointer(app, ui, rect, &response, &viewport);
    let viewport = Viewport { camera: app.session.canvases.camera.clone().unwrap_or(viewport.camera), width, height };
    let start = web_time::Instant::now();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, PAPER);
    let mut counts = (0usize, 0usize);
    let mut render_error = None;
    if let Some(view) = &app.session.canvases.view {
        for stroke in &view.strokes {
            if stroke.canvas == viewport.camera.canvas
                && let Err(error) = paint_stroke(&painter, rect.min, stroke, &viewport, &mut counts)
            {
                render_error.get_or_insert(error);
                break;
            }
        }
    }
    if render_error.is_none() {
        for stroke in &app.session.canvases.pending_strokes {
            if stroke.canvas == viewport.camera.canvas
                && let Err(error) = paint_stroke(&painter, rect.min, stroke, &viewport, &mut counts)
            {
                render_error.get_or_insert(error);
                break;
            }
        }
    }
    let draft = match app.ui.canvas.gesture.as_ref() {
        Some(Gesture::Draw(draft)) => Some(draft),
        _ => app.ui.canvas.unsaved_stroke.as_ref(),
    };
    if let Some(draft) = draft
        && render_error.is_none()
        && draft.viewport.camera.canvas == viewport.camera.canvas
        && let Some(active) = &app.session.canvases.active
        && let Ok(id) = scene::StrokeId::new("ffffffffffffffffffffffffffffffff")
    {
        let stroke = Stroke {
            id,
            canvas: active.id,
            owner: active.owner,
            revision: 0,
            anchor: draft.anchor,
            points: draft.points.clone(),
            width: draft.width,
            color: draft.color,
            erase: draft.erase,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };
        if let Err(error) = paint_stroke(&painter, rect.min, &stroke, &viewport, &mut counts) {
            render_error.get_or_insert(error);
        }
    }
    app.ui.canvas.render_ms = start.elapsed().as_secs_f64() * 1000.0;
    app.ui.canvas.drawn_paths = counts.0;
    app.ui.canvas.drawn_points = counts.1;
    if let Some(error) = render_error {
        set_error(app, format!("Cannot render this canvas view: {error}. Try Home or reopen this canvas; saved artwork remains unchanged."));
    }
    if response.hovered() && !app.ui.canvas.pan {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
    } else if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }
}

fn paint_stroke(painter: &egui::Painter, origin: Pos2, stroke: &Stroke, viewport: &Viewport, counts: &mut (usize, usize)) -> scene::Result<()> {
    let Some(projected) = scene::render::project(stroke, viewport)? else { return Ok(()) };
    let vertices = projected.fills.iter().map(Vec::len).fold(0usize, usize::saturating_add);
    if counts.1.saturating_add(vertices) > scene::round::MAX_MESH_VERTICES {
        return Err(scene::Error::Limit("visible geometry; zoom in or move closer"));
    }
    let rgba = projected.color.rgba;
    let color = if projected.erase {
        Color32::from_rgba_unmultiplied(255, 255, 255, (rgba[3] * 255.0).round() as u8)
    } else {
        Color32::from_rgba_unmultiplied(
            (rgba[0] * 255.0).round() as u8,
            (rgba[1] * 255.0).round() as u8,
            (rgba[2] * 255.0).round() as u8,
            (rgba[3] * 255.0).round() as u8,
        )
    };
    for polygon in projected.fills {
        let points: Vec<Pos2> = polygon.into_iter().map(|[x, y]| origin + egui::vec2(x, y)).collect();
        counts.0 = counts.0.saturating_add(1);
        counts.1 = counts.1.saturating_add(points.len());
        if points.len() >= 3 {
            painter.add(egui::Shape::convex_polygon(points, color, egui::Stroke::NONE));
        }
    }
    if !projected.paths.is_empty() {
        let geometry = scene::round::mesh(
            &projected.paths,
            projected.width,
            [viewport.width, viewport.height],
            painter.ctx().pixels_per_point(),
            scene::round::MAX_MESH_VERTICES.saturating_sub(counts.1),
        )?;
        counts.0 = counts.0.saturating_add(projected.paths.len());
        counts.1 = counts.1.saturating_add(geometry.vertices.len());
        let mesh = egui::Mesh {
            indices: geometry.indices,
            vertices: geometry
                .vertices
                .into_iter()
                .map(|vertex| egui::epaint::Vertex {
                    pos: origin + egui::vec2(vertex.position[0], vertex.position[1]),
                    uv: egui::epaint::WHITE_UV,
                    color: color.gamma_multiply(vertex.coverage),
                })
                .collect(),
            ..Default::default()
        };
        painter.add(egui::Shape::mesh(mesh));
    }
    Ok(())
}
