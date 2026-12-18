//! Read-only creature references, per-segment bottom-edge height resize UI, and variable-height
//! sequential reveals. Artwork remains in the engine/service; this module paints granted textures
//! and keeps only viewer navigation and transient drag/input state.
use crate::{canvas::ViewXform, theme::Tokens};
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Key, Margin, Mesh, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, TextureId, Vec2, pos2, vec2,
};
use photocraft_engine::doc::{DocId, Document};
use photocraft_engine::party::room::RoomView;
use photocraft_engine::party::{AssetHash, AssignmentId, GameId, MAX_PLAYERS};
use photocraft_engine::rooms::corpse::{self, BAND_HEIGHT, MAX_BAND_HEIGHT, MIN_BAND_HEIGHT, SEAM_HEIGHT, WIDTH};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorpseHeightDrag {
    pub doc_id: DocId,
    pub start_height: u32,
    pub safe_min: u32,
    pub preview_height: u32,
    pub grab_offset_doc_y_tenths: i32,
    pub clamped_by_artwork: bool,
    pub clamped_by_limit: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CorpseHeightAction {
    Apply { height: u32, allow_crop: bool },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CorpseUi {
    pub game: Option<GameId>,
    pub chain: u8,
    /// Viewer-only mask. It never modifies or exports an artwork buffer.
    pub visible_parts: u8,
    /// Viewer-only reveal zoom (`0.0` = auto-fit to stage viewport, else clamped to `0.05..=4.0`).
    #[serde(skip)]
    pub reveal_zoom: f32,
    /// Viewer-only reveal pan offset in viewport points from the centered stage origin.
    #[serde(skip)]
    pub reveal_pan: [f32; 2],
    /// Viewer-only isolated segment (`0 = Head`, `1 = Torso`, `2 = Legs`, `None = assembled view`).
    #[serde(skip)]
    pub isolated_part: Option<u8>,
    /// Active bottom-edge resize drag preview (never persisted or serialized).
    #[serde(skip)]
    pub height_drag: Option<CorpseHeightDrag>,
    /// Numeric height input in the left reference panel.
    #[serde(skip)]
    pub draft_height: u32,
    /// Last synchronized `(DocId, height)` for `draft_height`.
    #[serde(skip)]
    pub draft_height_sync: Option<(DocId, u32)>,
    /// Target height awaiting explicit user crop confirmation when shrinking past artwork.
    #[serde(skip)]
    pub pending_crop_height: Option<u32>,
    /// Contextual explanation when a drag hits the artwork bound or min/max limits.
    #[serde(skip)]
    pub height_notice: Option<String>,
    /// Assignment whose previous-player height-change notice was explicitly dismissed.
    #[serde(skip)]
    pub dismissed_prev_height: Option<AssignmentId>,
}
impl Default for CorpseUi {
    fn default() -> Self {
        Self {
            game: None,
            chain: 0,
            visible_parts: 1,
            reveal_zoom: 0.0,
            reveal_pan: [0.0, 0.0],
            isolated_part: None,
            height_drag: None,
            draft_height: BAND_HEIGHT,
            draft_height_sync: None,
            pending_crop_height: None,
            height_notice: None,
            dismissed_prev_height: None,
        }
    }
}
impl CorpseUi {
    /// Switch to another creature chain, restarting sequential reveal at the head and resetting zoom/pan.
    pub fn select_chain(&mut self, chain: u8) {
        if self.chain != chain {
            self.chain = chain;
            self.visible_parts = 1;
            self.isolated_part = None;
            self.reset_reveal_view();
        }
    }
    /// Reset reveal pan and zoom back to automatic viewport-fit.
    pub fn reset_reveal_view(&mut self) {
        self.reveal_zoom = 0.0;
        self.reveal_pan = [0.0, 0.0];
    }
    pub fn cancel_height_drag(&mut self) {
        self.height_drag = None;
    }
}

/// Compact button label for an Exquisite Corpse segment (`0 = Head`, `1 = Torso`, `2 = Legs`).
pub(crate) fn part_short_name(round: u8) -> &'static str {
    match round {
        0 => "Head",
        1 => "Torso",
        2 => "Legs",
        _ => "Part",
    }
}

pub fn seam_caption(ui: &mut egui::Ui, round: u8, missing: bool, current_height: u32) {
    let tokens = Tokens::get(ui.ctx());
    ui.strong(format!("Draw the {}", corpse::part_name(round).to_lowercase()));
    if round == 0 {
        ui.label(RichText::new("Draw down to the bottom edge so the next player can connect the torso.").small().color(tokens.text_dim));
    } else if missing {
        ui.label(
            RichText::new("The preceding part was not submitted. Draw your part independently; the reveal will label the missing part.")
                .small()
                .color(tokens.text_dim),
        );
    } else {
        ui.label(
            RichText::new(format!("Match the locked 24 px strip above your drawing. Only your {WIDTH} × {current_height} segment is submitted."))
                .small()
                .color(tokens.text_dim),
        );
        if round == 1 {
            ui.label(RichText::new("Draw down to the bottom edge so the next player can connect the legs.").small().color(tokens.text_dim));
        }
    }
}

/// Accessible numeric segment height control in the left reference panel, with explicit
/// undoable confirmation whenever shrinking would remove existing artwork.
pub fn segment_height_controls(
    ui: &mut egui::Ui,
    state: &mut CorpseUi,
    doc: &Document,
    enabled: bool,
    disabled_reason: Option<&str>,
) -> Option<CorpseHeightAction> {
    let current = doc.size.height;
    let sync_key = (doc.id, current);
    if state.draft_height_sync != Some(sync_key) {
        state.draft_height = current.clamp(MIN_BAND_HEIGHT, MAX_BAND_HEIGHT);
        state.draft_height_sync = Some(sync_key);
        state.pending_crop_height = None;
    }
    if !enabled {
        state.pending_crop_height = None;
    }

    ui.separator();
    ui.strong("Segment height");
    ui.weak(format!("{WIDTH} × {current} px · width fixed"));

    let mut requested: Option<u32> = None;
    let tip = disabled_reason.unwrap_or("Resize only your current segment height (128–2048 px). Top seam stays anchored.");
    ui.horizontal(|ui| {
        ui.label("Height");
        let input = ui
            .add_enabled(enabled, egui::DragValue::new(&mut state.draft_height).range(MIN_BAND_HEIGHT..=MAX_BAND_HEIGHT).speed(2.0).suffix(" px"))
            .on_hover_text(tip)
            .on_disabled_hover_text(tip);
        crate::komaphone_workspace::remember(ui, "corpse.height.input", &input);
        let enter_apply = enabled && input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let apply = ui.add_enabled(enabled && state.draft_height != current, egui::Button::new("Apply")).on_hover_text(tip).on_disabled_hover_text(tip);
        crate::komaphone_workspace::remember(ui, "corpse.height.apply", &apply);
        if (apply.clicked() || enter_apply) && state.draft_height != current {
            requested = Some(state.draft_height);
        }
    });

    let reset = ui
        .add_enabled(enabled && current != BAND_HEIGHT, egui::Button::new(format!("Default ({BAND_HEIGHT} px)")))
        .on_hover_text("Return this segment to the default 512 px height")
        .on_disabled_hover_text(tip);
    crate::komaphone_workspace::remember(ui, "corpse.height.reset", &reset);
    if reset.clicked() && current != BAND_HEIGHT {
        state.draft_height = BAND_HEIGHT;
        requested = Some(BAND_HEIGHT);
    }

    if let Some(target) = requested {
        let clamped = target.clamp(MIN_BAND_HEIGHT, MAX_BAND_HEIGHT);
        if clamped < current {
            let safe_min = corpse::safe_min_height(doc);
            if clamped < safe_min {
                state.pending_crop_height = Some(clamped);
                state.height_notice = None;
            } else {
                state.pending_crop_height = None;
                state.height_notice = None;
                return Some(CorpseHeightAction::Apply { height: clamped, allow_crop: false });
            }
        } else {
            state.pending_crop_height = None;
            state.height_notice = None;
            return Some(CorpseHeightAction::Apply { height: clamped, allow_crop: false });
        }
    }

    let tokens = Tokens::get(ui.ctx());
    let crop_scroll_id = egui::Id::unique("komaphone-corpse-crop-scrolled");
    if let Some(pending) = state.pending_crop_height {
        let safe_min = corpse::safe_min_height(doc);
        if !enabled || pending >= safe_min {
            state.pending_crop_height = None;
            ui.ctx().data_mut(|data| data.remove::<u32>(crop_scroll_id));
        } else {
            let trimmed = safe_min.saturating_sub(pending);
            let mut action = None;
            let frame_resp =
                egui::Frame::new().fill(tokens.card).stroke(Stroke::new(1.0, tokens.warning)).corner_radius(4.0).inner_margin(6.0).show(ui, |ui| {
                    ui.set_min_width(ui.available_width().max(1.0));
                    ui.colored_label(tokens.warning, "Confirm crop");
                    ui.label(
                        RichText::new(format!(
                            "Artwork reaches {safe_min} px. Shrinking to {pending} px removes {trimmed} px at the bottom (undoable with Ctrl+Z)."
                        ))
                        .small(),
                    );
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                        let confirm = ui.button("Crop & resize");
                        crate::komaphone_workspace::remember(ui, "corpse.height.confirmCrop", &confirm);
                        if confirm.clicked() {
                            state.pending_crop_height = None;
                            state.height_notice = None;
                            action = Some(CorpseHeightAction::Apply { height: pending, allow_crop: true });
                        }
                        if safe_min < current {
                            let fit = ui.button(format!("Keep artwork ({safe_min} px)"));
                            crate::komaphone_workspace::remember(ui, "corpse.height.fitArtwork", &fit);
                            if fit.clicked() {
                                state.draft_height = safe_min;
                                state.pending_crop_height = None;
                                state.height_notice = None;
                                action = Some(CorpseHeightAction::Apply { height: safe_min, allow_crop: false });
                            }
                        }
                        let cancel = ui.button("Cancel");
                        crate::komaphone_workspace::remember(ui, "corpse.height.cancelCrop", &cancel);
                        if cancel.clicked() {
                            state.draft_height = current;
                            state.pending_crop_height = None;
                        }
                    });
                });
            let last_scrolled = ui.ctx().data(|data| data.get_temp::<u32>(crop_scroll_id));
            if last_scrolled != Some(pending) {
                frame_resp.response.scroll_to_me(Some(egui::Align::Max));
                ui.ctx().data_mut(|data| data.insert_temp(crop_scroll_id, pending));
            }
            if action.is_some() {
                ui.ctx().data_mut(|data| data.remove::<u32>(crop_scroll_id));
                return action;
            }
        }
    } else {
        ui.ctx().data_mut(|data| data.remove::<u32>(crop_scroll_id));
    }

    if let Some(notice) = &state.height_notice {
        ui.colored_label(tokens.warning, notice);
    } else if enabled {
        ui.weak(format!("Drag the bottom canvas handle or enter {MIN_BAND_HEIGHT}–{MAX_BAND_HEIGHT} px. Top seam stays anchored."));
    } else if let Some(reason) = disabled_reason {
        ui.weak(reason);
    }
    None
}

struct BottomHandleGeometry {
    bl: Pos2,
    br: Pos2,
    rect: Rect,
    vertical_cursor: bool,
}

fn bottom_handle_geometry(xf: &ViewXform, height: u32) -> Option<BottomHandleGeometry> {
    let bl = xf.to_screen(0.0, height as f32);
    let br = xf.to_screen(WIDTH as f32, height as f32);
    if !bl.is_finite() || !br.is_finite() {
        return None;
    }
    let mid = bl.lerp(br, 0.5);
    let step = xf.to_screen(WIDTH as f32 * 0.5, height as f32 + 1.0) - mid;
    let normal = if step.is_finite() && step.length_sq() > 1e-6 { step.normalized() } else { vec2(0.0, 1.0) };
    let edge_len = (br - bl).length();
    let vertical_cursor = normal.y.abs() >= normal.x.abs();
    // Place the grabber pill cleanly outside the bottom pixel edge (3 pt gap + 22 pt thickness).
    let pill_len = (edge_len * 0.55).clamp(132.0, 224.0);
    let pill_thickness = 22.0;
    let center = mid + normal * (3.0 + pill_thickness * 0.5);
    let size = if vertical_cursor { vec2(pill_len, pill_thickness) } else { vec2(pill_thickness, pill_len) };
    let rect = Rect::from_center_size(center, size);
    if !rect.min.is_finite() || !rect.max.is_finite() {
        return None;
    }
    Some(BottomHandleGeometry { bl, br, rect, vertical_cursor })
}

pub fn height_handle_cursor(state: &CorpseUi, xf: &ViewXform, height: u32, hover: Option<Pos2>, enabled: bool) -> Option<CursorIcon> {
    if let Some(drag) = &state.height_drag {
        let g = bottom_handle_geometry(xf, drag.preview_height)?;
        return Some(if g.vertical_cursor { CursorIcon::ResizeVertical } else { CursorIcon::ResizeHorizontal });
    }
    if !enabled {
        return None;
    }
    let pos = hover?;
    let g = bottom_handle_geometry(xf, height)?;
    g.rect.contains(pos).then_some(if g.vertical_cursor { CursorIcon::ResizeVertical } else { CursorIcon::ResizeHorizontal })
}

/// Handle primary-pointer drag on the Exquisite Corpse bottom-edge resize handle.
/// Returns `(pointer_consumed, optional_commit_action)`.
pub fn handle_height_drag(
    ui: &egui::Ui,
    response: &egui::Response,
    xf: &ViewXform,
    doc: &Document,
    enabled: bool,
    state: &mut CorpseUi,
) -> (bool, Option<CorpseHeightAction>) {
    if !enabled {
        state.height_drag = None;
        return (false, None);
    }
    if state.height_drag.as_ref().is_some_and(|drag| drag.doc_id != doc.id) {
        state.height_drag = None;
    }
    if let Some(drag) = state.height_drag.as_mut() {
        let cancel = ui.input(|i| i.key_pressed(Key::Escape) || i.pointer.secondary_pressed());
        if cancel {
            state.height_drag = None;
            return (true, None);
        }
        let pointer_pos = ui.ctx().pointer_latest_pos().or_else(|| response.interact_pointer_pos());
        let primary_down = ui.input(|i| i.pointer.primary_down());
        if let Some(pos) = pointer_pos {
            let doc_y = xf.to_doc(pos)[1] - (f64::from(drag.grab_offset_doc_y_tenths) / 10.0);
            if doc_y.is_finite() {
                let raw = doc_y.round() as i32;
                let limit_note = if raw < MIN_BAND_HEIGHT as i32 {
                    Some("Min height 128 px")
                } else if raw > MAX_BAND_HEIGHT as i32 {
                    Some("Max height 2048 px")
                } else {
                    None
                };
                let clamped = raw.clamp(MIN_BAND_HEIGHT as i32, MAX_BAND_HEIGHT as i32) as u32;
                if clamped < drag.safe_min {
                    drag.preview_height = drag.safe_min;
                    drag.clamped_by_artwork = true;
                    drag.clamped_by_limit = None;
                } else {
                    drag.preview_height = clamped;
                    drag.clamped_by_artwork = false;
                    drag.clamped_by_limit = limit_note;
                }
            }
        }
        if !primary_down {
            let finished = state.height_drag.take();
            if let Some(finished) = finished {
                if finished.clamped_by_artwork {
                    state.height_notice = Some(format!(
                        "Stopped at {} px to keep existing artwork intact. Use the left panel height control to crop explicitly (undoable).",
                        finished.safe_min
                    ));
                } else {
                    state.height_notice = None;
                }
                if finished.preview_height != finished.start_height {
                    return (true, Some(CorpseHeightAction::Apply { height: finished.preview_height, allow_crop: false }));
                }
            }
            return (true, None);
        }
        ui.ctx().request_repaint();
        return (true, None);
    }

    let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
    if !primary_pressed {
        return (false, None);
    }
    let Some(pos) = response.hover_pos().or_else(|| ui.input(|i| i.pointer.interact_pos())) else {
        return (false, None);
    };
    if !xf.rect.contains(pos) {
        return (false, None);
    }
    let Some(g) = bottom_handle_geometry(xf, doc.size.height) else {
        return (false, None);
    };
    if !g.rect.contains(pos) {
        return (false, None);
    }
    let doc_y = xf.to_doc(pos)[1];
    let grab_offset = if doc_y.is_finite() { (doc_y - f64::from(doc.size.height)).clamp(-64.0, 64.0) } else { 0.0 };
    let safe_min = corpse::safe_min_height(doc);
    state.pending_crop_height = None;
    state.height_drag = Some(CorpseHeightDrag {
        doc_id: doc.id,
        start_height: doc.size.height,
        safe_min,
        preview_height: doc.size.height,
        grab_offset_doc_y_tenths: (grab_offset * 10.0).round() as i32,
        clamped_by_artwork: false,
        clamped_by_limit: None,
    });
    ui.ctx().request_repaint();
    (true, None)
}

fn draw_dashed_segment(painter: &egui::Painter, a: Pos2, b: Pos2, dash: f32, gap: f32, stroke: Stroke) {
    let delta = b - a;
    let total = delta.length();
    if !total.is_finite() || total <= 1e-3 || dash <= 0.0 {
        return;
    }
    let dir = delta / total;
    let step = dash + gap.max(1.0);
    let mut t = 0.0;
    while t < total {
        let end = (t + dash).min(total);
        painter.line_segment([a + dir * t, a + dir * end], stroke);
        t += step;
    }
}

/// Paint the Exquisite Corpse bottom-edge drag handle and live non-scaling height preview.
pub fn height_handle_overlay(
    ctx: &egui::Context,
    painter: &egui::Painter,
    xf: &ViewXform,
    current_height: u32,
    enabled: bool,
    state: &CorpseUi,
    hover_pos: Option<Pos2>,
) {
    if !enabled && state.height_drag.is_none() {
        crate::komaphone_workspace::forget_rect(ctx, "corpse.height.handle");
        return;
    }
    let active_height = state.height_drag.as_ref().map_or(current_height, |drag| drag.preview_height);
    let Some(g) = bottom_handle_geometry(xf, active_height) else {
        crate::komaphone_workspace::forget_rect(ctx, "corpse.height.handle");
        return;
    };
    if enabled {
        crate::komaphone_workspace::remember_rect(ctx, painter.clip_rect(), "corpse.height.handle", g.rect);
    } else {
        crate::komaphone_workspace::forget_rect(ctx, "corpse.height.handle");
    }
    let tokens = Tokens::get(ctx);
    let hovered = state.height_drag.is_some() || hover_pos.is_some_and(|p| g.rect.contains(p));

    if let Some(drag) = &state.height_drag {
        let cur_l = xf.to_screen(0.0, current_height as f32);
        let cur_r = xf.to_screen(WIDTH as f32, current_height as f32);
        let new_l = g.bl;
        let new_r = g.br;
        if drag.preview_height != current_height && cur_l.is_finite() && cur_r.is_finite() {
            let fill = if drag.preview_height > current_height { tokens.accent_soft.gamma_multiply(0.55) } else { tokens.scrim.gamma_multiply(0.45) };
            let quad = vec![cur_l, cur_r, new_r, new_l];
            painter.add(egui::Shape::convex_polygon(quad, fill, Stroke::NONE));
            let rail = Stroke::new(1.5, tokens.accent);
            draw_dashed_segment(painter, cur_l, new_l, 6.0, 4.0, rail);
            draw_dashed_segment(painter, cur_r, new_r, 6.0, 4.0, rail);
        }
        let guide_color = if drag.clamped_by_artwork { tokens.warning } else { tokens.accent };
        painter.line_segment([new_l, new_r], Stroke::new(2.0, guide_color));

        let label = if drag.clamped_by_artwork {
            format!("↕ {WIDTH} × {} px · artwork limit", drag.preview_height)
        } else if let Some(limit) = drag.clamped_by_limit {
            format!("↕ {WIDTH} × {} px · {limit}", drag.preview_height)
        } else {
            let delta = drag.preview_height as i32 - drag.start_height as i32;
            format!("↕ {WIDTH} × {} px ({delta:+})", drag.preview_height)
        };
        let badge_w = if g.vertical_cursor { g.rect.width().max(220.0) } else { 220.0 };
        let clip = painter.clip_rect().shrink(3.0);
        let badge_h = 24.0;
        let center_x = g.rect.center().x.clamp(clip.left() + badge_w * 0.5, (clip.right() - badge_w * 0.5).max(clip.left() + badge_w * 0.5));
        let center_y = g.rect.center().y.clamp(clip.top() + badge_h * 0.5, (clip.bottom() - badge_h * 0.5).max(clip.top() + badge_h * 0.5));
        let badge = Rect::from_center_size(pos2(center_x, center_y), vec2(badge_w, badge_h));
        painter.rect_filled(badge, 12.0, tokens.card);
        painter.rect_stroke(badge, 12.0, Stroke::new(1.5, guide_color), StrokeKind::Inside);
        painter.text(badge.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.5), tokens.text);
        return;
    }

    let edge_stroke = Stroke::new(if hovered { 1.5 } else { 1.0 }, if hovered { tokens.accent } else { tokens.accent_border });
    painter.line_segment([g.bl, g.br], edge_stroke);

    let bg = if hovered { tokens.hover } else { tokens.card };
    let border = if hovered { tokens.accent } else { tokens.card_border };
    painter.rect_filled(g.rect, 11.0, bg);
    painter.rect_stroke(g.rect, 11.0, Stroke::new(1.0, border), StrokeKind::Inside);
    let label = if g.vertical_cursor {
        if g.rect.width() >= 180.0 { format!("↕ Drag height · {current_height} px") } else { format!("↕ {current_height} px") }
    } else {
        "↔".into()
    };
    painter.text(g.rect.center(), Align2::CENTER_CENTER, label, FontId::proportional(11.0), if hovered { tokens.text } else { tokens.text_dim });
}

fn seam_corners(xf: &ViewXform) -> [Pos2; 4] {
    [xf.to_screen(0.0, -(SEAM_HEIGHT as f32)), xf.to_screen(WIDTH as f32, -(SEAM_HEIGHT as f32)), xf.to_screen(WIDTH as f32, 0.0), xf.to_screen(0.0, 0.0)]
}

/// Draw above (never over) the editable band, following pan, zoom, view rotation and
/// flip exactly. This only paints: it registers no editable/interactable region.
pub fn seam_overlay(painter: &egui::Painter, xf: &ViewXform, texture: TextureId) {
    let corners = seam_corners(xf);
    if !corners.iter().all(|corner| corner.is_finite()) {
        return;
    }
    let mut mesh = Mesh::with_texture(texture);
    for (pos, uv) in corners.into_iter().zip([pos2(0.0, 0.0), pos2(1.0, 0.0), pos2(1.0, 1.0), pos2(0.0, 1.0)]) {
        // White tint preserves the color-managed artwork; UI decoration uses tokens.
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color: Color32::WHITE });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
    let tokens = Tokens::get(painter.ctx());
    painter.line_segment([corners[3], corners[2]], Stroke::new(1.0, tokens.accent_border));
}

const MIN_REVEAL_ZOOM: f32 = 0.05;
const MAX_REVEAL_ZOOM: f32 = 4.0;
const REVEAL_ZOOM_STEP: f32 = 1.25;
const REVEAL_SIDE_PANEL_WIDTH: f32 = 248.0;
const REVEAL_STAGE_PAD: f32 = 12.0;

fn tracked_choice(ui: &mut egui::Ui, value: &mut u8, next: u8, label: &str, control: &str) -> bool {
    let tokens = Tokens::get(ui.ctx());
    let selected = *value == next;
    let fill = if selected { tokens.primary_bg } else { tokens.field };
    let border = if selected { tokens.accent_border } else { tokens.field_border };
    let text_color = if selected { tokens.primary_text } else { tokens.text };
    let response = ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(text_color))
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(4))
            .min_size(vec2(0.0, 26.0)),
    );
    crate::komaphone_workspace::remember(ui, control, &response);
    if response.clicked() {
        *value = next;
        true
    } else {
        false
    }
}

fn inspect_part_button(ui: &mut egui::Ui, label: &str, control: &str, selected: bool, enabled: bool, tokens: &Tokens) -> egui::Response {
    let (fill, border, color) = if !enabled {
        (tokens.field, tokens.field_border, tokens.text_dim)
    } else if selected {
        (tokens.primary_bg, tokens.accent_border, tokens.primary_text)
    } else {
        (tokens.field, tokens.field_border, tokens.text)
    };
    let response = ui
        .add_enabled(
            enabled,
            egui::Button::new(RichText::new(label).size(11.5).color(color))
                .fill(fill)
                .stroke(Stroke::new(1.0, border))
                .corner_radius(CornerRadius::same(3))
                .min_size(vec2(0.0, 24.0)),
        )
        .on_disabled_hover_text("Reveal this part first to inspect it");
    crate::komaphone_workspace::remember(ui, control, &response);
    response
}

fn reveal_zoom_button(ui: &mut egui::Ui, label: &str, control: &str, enabled: bool, active: bool, tokens: &Tokens) -> egui::Response {
    let fill = if !enabled {
        tokens.field
    } else if active {
        tokens.primary_bg
    } else {
        tokens.field
    };
    let border = if !enabled {
        tokens.field_border
    } else if active {
        tokens.accent_border
    } else {
        tokens.field_border
    };
    let color = if !enabled {
        tokens.text_dim
    } else if active {
        tokens.primary_text
    } else {
        tokens.text
    };
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(label).size(12.0).color(color))
            .fill(fill)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(CornerRadius::same(3))
            .min_size(vec2(26.0, 24.0)),
    );
    crate::komaphone_workspace::remember(ui, control, &response);
    response
}

fn reveal_fit_scale(inner_size: Vec2, total_height: u32) -> f32 {
    let stage_w = inner_size.x.max(1.0);
    let stage_h = inner_size.y.max(1.0);
    let total_h = total_height.max(1) as f32;
    (stage_w / WIDTH as f32).min(stage_h / total_h).clamp(MIN_REVEAL_ZOOM, 1.0)
}

fn clamp_reveal_pan(pan: [f32; 2], inner_size: Vec2, art_size: Vec2) -> [f32; 2] {
    let px = if pan[0].is_finite() { pan[0] } else { 0.0 };
    let py = if pan[1].is_finite() { pan[1] } else { 0.0 };
    let max_x = ((art_size.x - inner_size.x.max(1.0)) * 0.5).max(0.0);
    let max_y = ((art_size.y - inner_size.y.max(1.0)) * 0.5).max(0.0);
    [px.clamp(-max_x, max_x), py.clamp(-max_y, max_y)]
}

fn sanitize_reveal_view(state: &mut CorpseUi) {
    if !state.reveal_zoom.is_finite() || state.reveal_zoom <= 0.0 {
        state.reveal_zoom = 0.0;
    } else {
        state.reveal_zoom = state.reveal_zoom.clamp(MIN_REVEAL_ZOOM, MAX_REVEAL_ZOOM);
    }
    if !state.reveal_pan[0].is_finite() {
        state.reveal_pan[0] = 0.0;
    }
    if !state.reveal_pan[1].is_finite() {
        state.reveal_pan[1] = 0.0;
    }
}

fn reveal_stage_dimensions(available_size: Vec2) -> (bool, Vec2) {
    let avail_w = available_size.x.max(1.0);
    let avail_h = available_size.y.max(1.0);
    let wide = avail_w >= 820.0;
    let gap = 12.0;
    if wide {
        let stage_w = (avail_w - REVEAL_SIDE_PANEL_WIDTH - gap).max(320.0);
        let stage_h = avail_h.max(240.0);
        (true, vec2(stage_w, stage_h))
    } else {
        let stage_w = avail_w;
        let stage_h = (avail_h - 140.0).max(200.0);
        (false, vec2(stage_w, stage_h))
    }
}

fn render_credits_card(
    ui: &mut egui::Ui,
    chain: &corpse::CorpseChain,
    visible_parts: u8,
    isolated_part: Option<u8>,
    heights: [u32; 3],
    total_height: u32,
    tokens: &Tokens,
) {
    egui::Frame::NONE.fill(tokens.card).stroke(Stroke::new(1.0, tokens.card_border)).corner_radius(CornerRadius::same(4)).inner_margin(Margin::same(12)).show(
        ui,
        |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            if let Some(part_idx) = isolated_part.filter(|&p| usize::from(p) < usize::from(visible_parts))
                && let Some(part) = chain.parts.get(usize::from(part_idx))
            {
                egui::Frame::NONE
                    .fill(tokens.field)
                    .stroke(Stroke::new(1.0, tokens.accent_border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width().max(1.0));
                        ui.label(RichText::new("Inspecting part").small().strong().color(tokens.text_dim));
                        ui.label(
                            RichText::new(format!("{} · {}", corpse::part_name(part.assignment.round), part.author_name))
                                .strong()
                                .size(13.0)
                                .color(tokens.text),
                        );
                        ui.label(RichText::new(format!("{WIDTH} × {} px", part.height)).small().color(tokens.text_dim));
                        if let Some(reason) = &part.missing {
                            ui.label(RichText::new(format!("Missing: {reason}")).small().color(tokens.warning));
                        }
                        ui.add_space(2.0);
                        ui.label(RichText::new("Double-click preview or choose Full to return.").small().color(tokens.text_dim));
                    });
                ui.add_space(8.0);
            }
            ui.label(RichText::new("Credits & Dimensions").strong().size(13.0).color(tokens.text));
            ui.add_space(6.0);
            for part in chain.parts.iter().take(usize::from(visible_parts)) {
                ui.label(RichText::new(format!("{} · {}", corpse::part_name(part.assignment.round), part.author_name)).size(12.5).color(tokens.text));
                ui.label(RichText::new(format!("{WIDTH} × {} px", part.height)).small().color(tokens.text_dim));
                if let Some(reason) = &part.missing {
                    ui.label(RichText::new(format!("Missing: {reason}")).small().color(tokens.warning));
                }
                ui.add_space(4.0);
            }
            let hidden = 3usize.saturating_sub(usize::from(visible_parts));
            if hidden > 0 {
                let noun = if hidden == 1 { "part" } else { "parts" };
                ui.label(RichText::new(format!("{hidden} {noun} hidden — use the steps above to reveal.")).small().color(tokens.text_dim));
                ui.add_space(4.0);
            }
            ui.separator();
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!("{WIDTH} × {total_height} ({} + {} + {}) · credits stay outside artwork", heights[0], heights[1], heights[2]))
                    .small()
                    .color(tokens.text_dim),
            );
            ui.add_space(4.0);
            ui.label(RichText::new("Double-click a revealed part to inspect. Scroll to zoom, drag to pan.").small().color(tokens.text_dim));
        },
    );
}

fn paint_part_band(
    painter: &egui::Painter,
    band: Rect,
    part: &corpse::CorpsePart,
    texture: &mut impl FnMut(AssetHash) -> Option<(TextureId, Vec2)>,
    tokens: &Tokens,
) {
    if let Some(image) = part.image {
        if let Some((id, dimensions)) = texture(image.hash) {
            if dimensions == vec2(WIDTH as f32, part.height as f32) {
                painter.image(id, band, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            } else {
                painter.text(band.center(), Align2::CENTER_CENTER, "Invalid part dimensions", FontId::proportional(13.0), tokens.text);
            }
        } else {
            painter.text(band.center(), Align2::CENTER_CENTER, "Loading saved part…", FontId::proportional(13.0), tokens.text_dim);
        }
    } else {
        painter.text(band.center(), Align2::CENTER_CENTER, "Missing submission", FontId::proportional(13.0), tokens.text);
    }
}

fn paint_reveal_stage(
    ui: &mut egui::Ui,
    stage_size: Vec2,
    chain: &corpse::CorpseChain,
    state: &mut CorpseUi,
    texture: &mut impl FnMut(AssetHash) -> Option<(TextureId, Vec2)>,
    tokens: &Tokens,
) -> Rect {
    let heights = chain.parts.each_ref().map(|part| part.height);
    let isolated = state.isolated_part.filter(|&p| usize::from(p) < usize::from(state.visible_parts) && usize::from(p) < chain.parts.len());
    let total_height = match isolated {
        Some(idx) => chain.parts.get(usize::from(idx)).map_or(BAND_HEIGHT, |part| part.height).max(1),
        None => chain.total_height().max(1),
    };
    let (stage_rect, stage_resp) = ui.allocate_exact_size(stage_size, Sense::click_and_drag());
    crate::komaphone_workspace::remember(ui, "corpse.reveal.stage", &stage_resp);
    let inner_size = vec2((stage_rect.width() - REVEAL_STAGE_PAD * 2.0).max(1.0), (stage_rect.height() - REVEAL_STAGE_PAD * 2.0).max(1.0));
    let fit_scale = reveal_fit_scale(inner_size, total_height);
    let mut effective = if state.reveal_zoom <= 0.0 { fit_scale } else { state.reveal_zoom.clamp(MIN_REVEAL_ZOOM, MAX_REVEAL_ZOOM) };

    if stage_resp.hovered() {
        let zoom_delta = ui.input(|i| i.zoom_delta());
        let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
        let factor = if zoom_delta.is_finite() && (zoom_delta - 1.0).abs() > f32::EPSILON {
            zoom_delta
        } else if scroll_y.is_finite() && scroll_y.abs() > 0.1 {
            (1.0 + scroll_y * 0.0015).clamp(0.5, 2.0)
        } else {
            1.0
        };
        if (factor - 1.0).abs() > f32::EPSILON {
            let next = (effective * factor).clamp(MIN_REVEAL_ZOOM, MAX_REVEAL_ZOOM);
            if (next - effective).abs() > 1e-5 {
                let ratio = next / effective.max(MIN_REVEAL_ZOOM);
                if let Some(pointer) = stage_resp.hover_pos() {
                    let rel = pointer - stage_rect.center();
                    state.reveal_pan[0] = (state.reveal_pan[0] - rel.x) * ratio + rel.x;
                    state.reveal_pan[1] = (state.reveal_pan[1] - rel.y) * ratio + rel.y;
                } else {
                    state.reveal_pan[0] *= ratio;
                    state.reveal_pan[1] *= ratio;
                }
                state.reveal_zoom = next;
                effective = next;
            }
        }
    }

    let art_size = vec2(WIDTH as f32 * effective, total_height as f32 * effective);
    let dragging = stage_resp.dragged_by(egui::PointerButton::Primary);
    if dragging {
        let delta = stage_resp.drag_delta();
        if delta.is_finite() {
            state.reveal_pan[0] += delta.x;
            state.reveal_pan[1] += delta.y;
        }
    }
    state.reveal_pan = clamp_reveal_pan(state.reveal_pan, inner_size, art_size);
    let pannable = art_size.x > inner_size.x + 0.5 || art_size.y > inner_size.y + 0.5;

    let art_center = stage_rect.center() + vec2(state.reveal_pan[0], state.reveal_pan[1]);
    let art_rect = Rect::from_center_size(art_center, art_size);

    let frame_painter = ui.painter_at(stage_rect);
    frame_painter.rect(stage_rect, CornerRadius::same(4), tokens.field, Stroke::new(1.0, tokens.card_border), StrokeKind::Inside);

    let painter = ui.painter_at(stage_rect.shrink(1.0));
    painter.rect_filled(art_rect, 0.0, tokens.canvas);
    let hovered_band = if !dragging && isolated.is_none() {
        stage_resp.hover_pos().and_then(|pos| hit_test_band(art_rect, heights, pos)).filter(|&idx| usize::from(idx) < usize::from(state.visible_parts))
    } else {
        None
    };

    if let Some(idx) = isolated {
        if let Some(part) = chain.parts.get(usize::from(idx)) {
            paint_part_band(&painter, art_rect, part, texture, tokens);
        }
    } else {
        let bands = band_rects(art_rect, heights);
        for (index, part) in chain.parts.iter().enumerate() {
            let band = bands[index];
            if index >= usize::from(state.visible_parts) {
                painter.rect_filled(band, 0.0, tokens.card);
                if index > 0 {
                    painter.hline(band.x_range(), band.top(), Stroke::new(1.0, tokens.card_border));
                }
                painter.text(band.center(), Align2::CENTER_CENTER, "Not revealed yet", FontId::proportional(13.0), tokens.text_dim);
            } else {
                paint_part_band(&painter, band, part, texture, tokens);
            }
        }
        if let Some(idx) = hovered_band
            && let Some(&band) = bands.get(usize::from(idx))
        {
            painter.rect_stroke(band, 0.0, Stroke::new(1.5, tokens.accent_border), StrokeKind::Inside);
        }
    }
    painter.rect_stroke(art_rect, 0.0, Stroke::new(1.0, tokens.card_border), StrokeKind::Outside);

    if stage_resp.double_clicked() {
        if isolated.is_some() {
            state.isolated_part = None;
            state.reset_reveal_view();
            ui.ctx().request_repaint();
        } else if let Some(pos) = stage_resp.interact_pointer_pos().or_else(|| ui.ctx().pointer_latest_pos())
            && let Some(hit) = hit_test_band(art_rect, heights, pos)
            && usize::from(hit) < usize::from(state.visible_parts)
        {
            state.isolated_part = Some(hit);
            state.reset_reveal_view();
            ui.ctx().request_repaint();
        }
    }

    if pannable {
        if dragging {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if stage_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
    } else if hovered_band.is_some() || (isolated.is_some() && stage_resp.hover_pos().is_some_and(|p| art_rect.contains(p))) {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    art_rect
}

#[derive(Clone, Copy)]
#[cfg(test)]
struct LastRevealArtRect(Rect);

/// Full and part-by-part views use precisely adjacent rectangles proportional to each
/// accepted segment height. Missing labels and authors are UI metadata, so they cannot
/// enter final artwork.
pub fn reveal(ui: &mut egui::Ui, room: &RoomView, state: &mut CorpseUi, texture: &mut impl FnMut(AssetHash) -> Option<(TextureId, Vec2)>) {
    let first = match corpse::reveal_chain(room, 0) {
        Ok(chain) => chain,
        Err(error) => {
            ui.label(error.to_string());
            return;
        }
    };
    if state.game != Some(first.game) {
        *state = CorpseUi { game: Some(first.game), ..Default::default() };
    }
    if usize::from(state.chain) >= room.members.len() {
        state.select_chain(0);
    }
    state.visible_parts = state.visible_parts.clamp(1, 3);
    if state.isolated_part.is_some_and(|p| p >= 3 || usize::from(p) >= usize::from(state.visible_parts)) {
        state.isolated_part = None;
        state.reset_reveal_view();
    }
    sanitize_reveal_view(state);

    let tokens = Tokens::get(ui.ctx());
    let mut selected_chain = state.chain;

    let preview_chain = corpse::reveal_chain(room, selected_chain).ok();
    let preview_total_h = preview_chain.as_ref().map_or(BAND_HEIGHT * 3, |c| match state.isolated_part {
        Some(idx) => c.parts.get(usize::from(idx)).map_or(BAND_HEIGHT, |part| part.height).max(1),
        None => c.total_height().max(1),
    });
    let est_avail = vec2(ui.available_width(), (ui.available_height() - 70.0).max(1.0));
    let (_, est_stage) = reveal_stage_dimensions(est_avail);
    let est_inner = vec2((est_stage.x - REVEAL_STAGE_PAD * 2.0).max(1.0), (est_stage.y - REVEAL_STAGE_PAD * 2.0).max(1.0));
    let est_fit = reveal_fit_scale(est_inner, preview_total_h);
    let est_effective = if state.reveal_zoom <= 0.0 { est_fit } else { state.reveal_zoom.clamp(MIN_REVEAL_ZOOM, MAX_REVEAL_ZOOM) };

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
        for index in 0..room.members.len().min(MAX_PLAYERS) {
            tracked_choice(ui, &mut selected_chain, index as u8, &format!("Creature {}", index + 1), &format!("corpse.chain.{index}"));
        }
        for stale in room.members.len()..MAX_PLAYERS {
            crate::komaphone_workspace::forget_rect(ui.ctx(), &format!("corpse.chain.{stale}"));
        }
    });
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
        let c1 = tracked_choice(ui, &mut state.visible_parts, 1, "1. Head", "corpse.reveal.head");
        let c2 = tracked_choice(ui, &mut state.visible_parts, 2, "2. + Torso", "corpse.reveal.torso");
        let c3 = tracked_choice(ui, &mut state.visible_parts, 3, "3. Full Creature", "corpse.reveal.full");
        if (c1 || c2 || c3) && state.isolated_part.is_some() {
            state.isolated_part = None;
            state.reset_reveal_view();
        }
        ui.add_space(4.0);
        ui.separator();
        ui.add_space(4.0);
        let mut next_isolated = state.isolated_part;
        let full_btn =
            inspect_part_button(ui, "Full", "corpse.inspect.full", state.isolated_part.is_none(), true, &tokens).on_hover_text("Show the assembled creature");
        if full_btn.clicked() {
            next_isolated = None;
        }
        for (index, label) in [(0u8, "Head"), (1, "Torso"), (2, "Legs")] {
            let revealed = usize::from(index) < usize::from(state.visible_parts);
            let btn = inspect_part_button(ui, label, &format!("corpse.inspect.{index}"), state.isolated_part == Some(index), revealed, &tokens)
                .on_hover_text(format!("Inspect {} on its own", corpse::part_name(index).to_lowercase()));
            if btn.clicked() && revealed {
                next_isolated = Some(index);
            }
        }
        if next_isolated != state.isolated_part {
            state.isolated_part = next_isolated;
            state.reset_reveal_view();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let zoom_in = reveal_zoom_button(ui, "+", "corpse.reveal.zoomIn", est_effective < MAX_REVEAL_ZOOM - 1e-4, false, &tokens);
            let pct = format!("{}%", (est_effective * 100.0).round() as u32);
            ui.add_sized([44.0, 24.0], egui::Label::new(RichText::new(pct).size(12.0).color(tokens.text_dim)));
            let zoom_out = reveal_zoom_button(ui, "-", "corpse.reveal.zoomOut", est_effective > MIN_REVEAL_ZOOM + 1e-4, false, &tokens);
            let fit = reveal_zoom_button(ui, "Fit", "corpse.reveal.fit", true, state.reveal_zoom <= 0.0, &tokens);
            if fit.clicked() {
                state.reset_reveal_view();
            } else if zoom_in.clicked() {
                let next = (est_effective * REVEAL_ZOOM_STEP).clamp(MIN_REVEAL_ZOOM, MAX_REVEAL_ZOOM);
                let ratio = next / est_effective.max(MIN_REVEAL_ZOOM);
                state.reveal_pan = [state.reveal_pan[0] * ratio, state.reveal_pan[1] * ratio];
                state.reveal_zoom = next;
            } else if zoom_out.clicked() {
                let next = (est_effective / REVEAL_ZOOM_STEP).clamp(MIN_REVEAL_ZOOM, MAX_REVEAL_ZOOM);
                let ratio = next / est_effective.max(MIN_REVEAL_ZOOM);
                state.reveal_pan = [state.reveal_pan[0] * ratio, state.reveal_pan[1] * ratio];
                state.reveal_zoom = next;
            }
        });
    });
    state.select_chain(selected_chain);
    ui.add_space(8.0);

    let chain = match corpse::reveal_chain(room, state.chain) {
        Ok(chain) => chain,
        Err(error) => {
            ui.label(error.to_string());
            return;
        }
    };
    let heights = chain.parts.each_ref().map(|part| part.height);
    let total_height = chain.total_height().max(1);
    let (wide, stage_size) = reveal_stage_dimensions(ui.available_size());
    let art_rect = if wide {
        let mut rect = Rect::NOTHING;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            rect = paint_reveal_stage(ui, stage_size, &chain, state, texture, &tokens);
            ui.allocate_ui_with_layout(vec2(REVEAL_SIDE_PANEL_WIDTH, stage_size.y), egui::Layout::top_down(egui::Align::Min), |ui| {
                egui::ScrollArea::vertical().id_salt("corpse-reveal-credits").auto_shrink([false, true]).show(ui, |ui| {
                    render_credits_card(ui, &chain, state.visible_parts, state.isolated_part, heights, total_height, &tokens);
                });
            });
        });
        rect
    } else {
        let rect = paint_reveal_stage(ui, stage_size, &chain, state, texture, &tokens);
        ui.add_space(8.0);
        render_credits_card(ui, &chain, state.visible_parts, state.isolated_part, heights, total_height, &tokens);
        rect
    };
    #[cfg(test)]
    ui.ctx().data_mut(|data| data.insert_temp(egui::Id::unique("corpse-last-reveal-art-rect"), LastRevealArtRect(art_rect)));
    #[cfg(not(test))]
    let _ = art_rect;
}

/// Split `rect` vertically into three contiguous, gap-free segment bands proportional to each
/// accepted Exquisite Corpse segment height (`128–2048 px`). Falls back to equal thirds if the
/// heights sum to zero.
pub(crate) fn band_rects(rect: Rect, heights: [u32; 3]) -> [Rect; 3] {
    let h0 = f64::from(heights[0]);
    let h1 = f64::from(heights[1]);
    let h2 = f64::from(heights[2]);
    let total = h0 + h1 + h2;
    let (f0, f1) = if total > 0.0 && total.is_finite() { (h0 / total, (h0 + h1) / total) } else { (1.0 / 3.0, 2.0 / 3.0) };
    let y0 = rect.top();
    let h = f64::from(rect.height().max(0.0));
    let y1 = y0 + (h * f0) as f32;
    let y2 = y0 + (h * f1) as f32;
    let y3 = rect.bottom().max(y0);
    [
        Rect::from_min_max(pos2(rect.left(), y0), pos2(rect.right(), y1)),
        Rect::from_min_max(pos2(rect.left(), y1), pos2(rect.right(), y2)),
        Rect::from_min_max(pos2(rect.left(), y2), pos2(rect.right(), y3)),
    ]
}

/// Return the segment index (`0 = Head`, `1 = Torso`, `2 = Legs`) containing `pos` inside
/// `art_rect` using proportional segment heights, or `None` when outside or degenerate.
pub(crate) fn hit_test_band(art_rect: Rect, heights: [u32; 3], pos: Pos2) -> Option<u8> {
    if !pos.is_finite() || art_rect.width() <= 0.0 || art_rect.height() <= 0.0 || !art_rect.contains(pos) {
        return None;
    }
    let bands = band_rects(art_rect, heights);
    if pos.y < bands[1].top() {
        Some(0)
    } else if pos.y < bands[2].top() {
        Some(1)
    } else {
        Some(2)
    }
}

/// Normalized vertical UV crop rectangle for one segment (`0 = Head`, `1 = Torso`, `2 = Legs`)
/// inside an assembled Exquisite Corpse texture. Falls back to the full UV rect `(0,0)..=(1,1)`
/// if `part >= 3`, heights sum to zero, or the segment itself has zero height.
pub(crate) fn band_uv_rect(heights: [u32; 3], part: u8) -> Rect {
    let unit = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
    let h0 = f64::from(heights[0]);
    let h1 = f64::from(heights[1]);
    let h2 = f64::from(heights[2]);
    let total = h0 + h1 + h2;
    if !(total > 0.0 && total.is_finite()) {
        return unit;
    }
    let (v0, v1) = match part {
        0 => (0.0, h0 / total),
        1 => (h0 / total, (h0 + h1) / total),
        2 => ((h0 + h1) / total, 1.0),
        _ => return unit,
    };
    let v0 = (v0 as f32).clamp(0.0, 1.0);
    let v1 = (v1 as f32).clamp(0.0, 1.0);
    if v1 <= v0 { unit } else { Rect::from_min_max(pos2(0.0, v0), pos2(1.0, v1)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joining_strip_never_consumes_document_pixels_at_any_view_transform() {
        for (zoom, rotation, flip) in [(1.0, 0.0, false), (0.25, 0.0, false), (2.0, 90.0, false), (0.5, 27.0, true)] {
            let xf = ViewXform { rect: Rect::from_min_size(pos2(10.0, 20.0), vec2(800.0, 600.0)), zoom, center: [512.0, 256.0], flip, rotation, aspect: 1.0 };
            let corners = seam_corners(&xf);
            assert_eq!(corners[2], xf.to_screen(1024.0, 0.0));
            assert_eq!(corners[3], xf.to_screen(0.0, 0.0));
            for (corner, expected) in corners.into_iter().zip([[0.0, -24.0], [1024.0, -24.0], [1024.0, 0.0], [0.0, 0.0]]) {
                let result = xf.to_doc(corner);
                assert!((result[0] - expected[0]).abs() < 0.001);
                assert!((result[1] - expected[1]).abs() < 0.001);
            }
        }
    }

    #[test]
    fn reveal_bands_touch_without_gaps_and_match_variable_segment_ratios() {
        let outer = Rect::from_min_size(pos2(17.0, 19.0), vec2(256.0, 480.0));
        let bands = band_rects(outer, [192, 512, 1216]);
        assert_eq!(bands[0].top(), outer.top());
        assert_eq!(bands[0].bottom(), bands[1].top());
        assert_eq!(bands[1].bottom(), bands[2].top());
        assert_eq!(bands[2].bottom(), outer.bottom());
        assert!(bands.iter().all(|band| band.width() == outer.width()));
        assert!((bands[0].height() - 48.0).abs() < 0.01);
        assert!((bands[1].height() - 128.0).abs() < 0.01);
        assert!((bands[2].height() - 304.0).abs() < 0.01);
    }

    #[test]
    fn viewer_navigation_round_trips_without_serializing_textures_or_artwork() {
        let state = CorpseUi { game: Some(GameId::new(&format!("{:032x}", 4)).unwrap()), chain: 2, visible_parts: 2, ..Default::default() };
        let encoded = serde_json::to_string(&state).unwrap();
        let decoded: CorpseUi = serde_json::from_str(&encoded).unwrap();
        assert_eq!(state, decoded);
        assert!(!encoded.contains("rgba"));
        assert!(!encoded.contains("texture"));
        assert!(!encoded.contains("height_drag"));
    }

    #[test]
    fn selecting_another_creature_restarts_sequential_reveal_at_head() {
        let mut state = CorpseUi { game: Some(GameId::new(&format!("{:032x}", 9)).unwrap()), chain: 0, visible_parts: 3, ..Default::default() };
        // Re-selecting the current creature keeps its reveal progress.
        state.select_chain(0);
        assert_eq!((state.chain, state.visible_parts), (0, 3));
        // Advancing to the next creature restarts at Head.
        state.select_chain(1);
        assert_eq!((state.chain, state.visible_parts), (1, 1));
        // Switching mid-reveal (torso visible) to creature 3 or backward to creature 1 restarts at Head.
        state.visible_parts = 2;
        state.select_chain(2);
        assert_eq!((state.chain, state.visible_parts), (2, 1));
        state.visible_parts = 3;
        state.select_chain(0);
        assert_eq!((state.chain, state.visible_parts), (0, 1));
    }

    #[test]
    fn bottom_handle_sits_outside_canvas_pixels_under_zoom_and_rotation() {
        for (zoom, rotation, flip) in [(0.75, 0.0, false), (1.5, 0.0, false), (1.0, 90.0, false), (0.8, 0.0, true)] {
            let xf = ViewXform { rect: Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 800.0)), zoom, center: [512.0, 256.0], flip, rotation, aspect: 1.0 };
            let g = bottom_handle_geometry(&xf, 512).unwrap();
            let center_doc = xf.to_doc(g.rect.center());
            assert!(center_doc[1] > 512.0, "handle center must sit below bottom edge (doc_y={})", center_doc[1]);
        }
    }

    fn fixture_corpse_room(heights: [u32; 3]) -> RoomView {
        use photocraft_engine::party::room::{Assignment, MemberView, Phase, RevealedEntry};
        use photocraft_engine::party::{DeviceId, Mode, Participant, ParticipantId, ProjectId, RoomId};
        let game = GameId::new(&"c".repeat(32)).unwrap();
        let members: Vec<MemberView> = (0..3u8)
            .map(|i| MemberView {
                participant: Participant {
                    id: ParticipantId::new(&format!("{:032x}", i + 1)).unwrap(),
                    device: DeviceId::new(&format!("{:032x}", i + 11)).unwrap(),
                    display_name: format!("Artist {}", i + 1),
                },
                connected: true,
                ready: true,
            })
            .collect();
        let mut reveal_entries = Vec::new();
        for chain in 0..3u8 {
            for (round, &h) in heights.iter().enumerate() {
                let round = round as u8;
                let project = ProjectId::new(&format!("{:032x}", 200 + u16::from(chain) * 10 + u16::from(round))).unwrap();
                let assignment = Assignment {
                    id: photocraft_engine::party::AssignmentId { game, chain, round },
                    player: members[usize::from((chain + round) % 3)].participant.id,
                    project,
                };
                if h == BAND_HEIGHT {
                    reveal_entries.push(RevealedEntry::Missing { assignment, reason: "Fixture".into() });
                } else {
                    let hash = AssetHash::new(&format!("{:064x}", u16::from(chain) * 10 + u16::from(round) + 1)).unwrap();
                    let image = photocraft_engine::party::AssetRef { hash, bytes: 16 };
                    let ckpt =
                        photocraft_engine::party::CheckpointRef { id: photocraft_engine::party::CheckpointId::new(project.as_str()).unwrap(), asset: image };
                    reveal_entries.push(RevealedEntry::Artwork {
                        assignment,
                        revision: 1,
                        image,
                        checkpoint: ckpt,
                        replay: Box::new(photocraft_engine::party::ReplayRef {
                            id: photocraft_engine::party::ReplayId::new(project.as_str()).unwrap(),
                            manifest: None,
                            baseline: ckpt,
                            end_event: None,
                            event_count: 0,
                            duration_ms: 0,
                        }),
                        assets: vec![image],
                        extent: Some(photocraft_engine::party::ImageExtent { width: WIDTH, height: h }),
                    });
                }
            }
        }
        RoomView {
            id: RoomId::new(&"d".repeat(32)).unwrap(),
            revision: 5,
            epoch: 3,
            phase: Phase::Reveal,
            round: 2,
            mode: Mode::ExquisiteCorpse,
            timer_ms: None,
            moderator: members[0].participant.id,
            members,
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment: None,
            reveal: reveal_entries,
        }
    }

    #[test]
    fn reveal_is_uncapped_above_300px_at_1600x900_and_auto_fits_6144px_creature() {
        let ctx = egui::Context::default();
        crate::PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);

        let standard = fixture_corpse_room([512, 512, 512]);
        let mut state = CorpseUi::default();
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1600.0, 900.0));
        ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
            egui::CentralPanel::default().show(ui, |ui| reveal(ui, &standard, &mut state, &mut |_| None));
        })
        .textures_delta
        .clear();
        let art = ctx.data(|d| d.get_temp::<LastRevealArtRect>(egui::Id::unique("corpse-last-reveal-art-rect"))).unwrap().0;
        assert!(art.width() > 300.0, "expected uncapped 1024x1536 reveal width > 300 px at 1600x900, got {}", art.width());
        assert!(art.height() <= viewport.height(), "1024x1536 should fit vertically: {art:?}");
        assert!(crate::komaphone_workspace::control_rect(&ctx, "corpse.reveal.fit").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "corpse.reveal.zoomIn").is_some());
        assert!(crate::komaphone_workspace::control_rect(&ctx, "corpse.reveal.zoomOut").is_some());

        let tall = fixture_corpse_room([2048, 2048, 2048]);
        let mut tall_state = CorpseUi::default();
        ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
            egui::CentralPanel::default().show(ui, |ui| reveal(ui, &tall, &mut tall_state, &mut |_| None));
        })
        .textures_delta
        .clear();
        let tall_art = ctx.data(|d| d.get_temp::<LastRevealArtRect>(egui::Id::unique("corpse-last-reveal-art-rect"))).unwrap().0;
        assert!(tall_art.width() >= 1.0 && tall_art.height() <= viewport.height(), "1024x6144 must fit cleanly without vertical clipping: {tall_art:?}");
        assert!(viewport.contains_rect(tall_art), "tall creature must stay inside viewport: {tall_art:?}");
    }

    #[test]
    fn select_chain_resets_reveal_zoom_and_pan() {
        let mut state = CorpseUi { chain: 0, visible_parts: 3, reveal_zoom: 2.0, reveal_pan: [120.0, -340.0], isolated_part: Some(2), ..Default::default() };
        state.select_chain(0);
        assert_eq!(state.reveal_zoom, 2.0);
        assert_eq!(state.reveal_pan, [120.0, -340.0]);
        assert_eq!(state.isolated_part, Some(2));
        state.select_chain(1);
        assert_eq!(state.chain, 1);
        assert_eq!(state.visible_parts, 1);
        assert_eq!(state.reveal_zoom, 0.0);
        assert_eq!(state.reveal_pan, [0.0, 0.0]);
        assert_eq!(state.isolated_part, None);
    }

    #[test]
    fn variable_height_hit_test_and_uv_crop_never_divide_by_zero() {
        // Variable heights 128 + 512 + 1280 = 1920 -> fractions 1/15, 4/15, 10/15.
        let heights = [128, 512, 1280];
        let art = Rect::from_min_size(pos2(10.0, 20.0), vec2(200.0, 192.0));
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 19.9)), None);
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 25.0)), Some(0)); // y in [20, 32.8)
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 33.5)), Some(1)); // y in [32.8, 84.0)
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 83.0)), Some(1));
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 85.0)), Some(2)); // y in [84.0, 212.0]
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 212.0)), Some(2));
        assert_eq!(hit_test_band(art, heights, pos2(100.0, 212.5)), None);
        assert_eq!(hit_test_band(art, heights, pos2(f32::NAN, 50.0)), None);
        assert_eq!(hit_test_band(Rect::from_min_size(Pos2::ZERO, vec2(0.0, 100.0)), heights, pos2(0.0, 50.0)), None);

        let uv0 = band_uv_rect(heights, 0);
        let uv1 = band_uv_rect(heights, 1);
        let uv2 = band_uv_rect(heights, 2);
        assert!((uv0.top() - 0.0).abs() < 1e-5 && (uv0.bottom() - 128.0 / 1920.0).abs() < 1e-5);
        assert!((uv1.top() - 128.0 / 1920.0).abs() < 1e-5 && (uv1.bottom() - 640.0 / 1920.0).abs() < 1e-5);
        assert!((uv2.top() - 640.0 / 1920.0).abs() < 1e-5 && (uv2.bottom() - 1.0).abs() < 1e-5);
        // Out-of-range part index and zero-height inputs fall back cleanly without NaN.
        let unit = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        assert_eq!(band_uv_rect(heights, 3), unit);
        assert_eq!(band_uv_rect([0, 0, 0], 1), unit);
        assert_eq!(band_uv_rect([0, 512, 512], 0), unit);
        let zero_bands = band_rects(Rect::from_min_size(Pos2::ZERO, vec2(90.0, 90.0)), [0, 0, 0]);
        assert!((zero_bands[0].height() - 30.0).abs() < 0.01);
        assert!((zero_bands[1].height() - 30.0).abs() < 0.01);
        assert!((zero_bands[2].height() - 30.0).abs() < 0.01);
        // Legacy fixed-height 512/512/512 produces exact thirds.
        let legacy = [512, 512, 512];
        assert!((band_uv_rect(legacy, 1).height() - 1.0 / 3.0).abs() < 1e-5);
        assert_eq!(hit_test_band(Rect::from_min_size(Pos2::ZERO, vec2(100.0, 300.0)), legacy, pos2(50.0, 150.0)), Some(1));
    }

    #[test]
    fn reveal_part_isolation_respects_curtain_variable_heights_and_shows_author_credit() {
        let room = fixture_corpse_room([192, 512, 1216]);
        let mut state = CorpseUi { visible_parts: 1, ..Default::default() };
        let ctx = egui::Context::default();
        crate::PhotocraftApp::setup_context(&ctx, crate::theme::ThemeKind::Pro);
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
        let run = |state: &mut CorpseUi, time: f64, events: Vec<egui::Event>| -> Vec<String> {
            let mut texts = Vec::new();
            let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(viewport), time: Some(time), events, ..Default::default() }, |ui| {
                egui::CentralPanel::default().show(ui, |ui| reveal(ui, &room, state, &mut |_| None));
            });
            fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
                    _ => {}
                }
            }
            for s in &out.shapes {
                collect(&s.shape, &mut texts);
            }
            out.textures_delta.clear();
            texts
        };
        let click_pos = |state: &mut CorpseUi, pos: Pos2, t: f64| {
            run(
                state,
                t,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
                ],
            );
            run(state, t + 0.02, vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
        };

        // Initially only Head is revealed: Torso/Legs cannot be isolated via button or double-click.
        run(&mut state, 0.0, vec![]);
        let torso_btn = crate::komaphone_workspace::control_rect(&ctx, "corpse.inspect.1").expect("torso inspect button").center();
        click_pos(&mut state, torso_btn, 0.1);
        assert_eq!(state.isolated_part, None, "unrevealed torso must not be isolatable");
        let art = ctx.data(|d| d.get_temp::<LastRevealArtRect>(egui::Id::unique("corpse-last-reveal-art-rect"))).unwrap().0;
        let bands = band_rects(art, [192, 512, 1216]);
        click_pos(&mut state, bands[2].center(), 0.2);
        click_pos(&mut state, bands[2].center(), 0.28);
        assert_eq!(state.isolated_part, None, "double-clicking unrevealed legs must not isolate them");

        // Reveal all 3 parts; double-click the variable-height legs band (1216 px) to isolate it.
        // Advance time well past egui's multi-click window (0.5 s) so this is a fresh double-click.
        state.visible_parts = 3;
        run(&mut state, 0.9, vec![]);
        let art = ctx.data(|d| d.get_temp::<LastRevealArtRect>(egui::Id::unique("corpse-last-reveal-art-rect"))).unwrap().0;
        let bands = band_rects(art, [192, 512, 1216]);
        // Toolbar inspect buttons must not overlap Fit at 1280x720.
        let legs_btn_r = crate::komaphone_workspace::control_rect(&ctx, "corpse.inspect.2").unwrap();
        let fit_r = crate::komaphone_workspace::control_rect(&ctx, "corpse.reveal.fit").unwrap();
        assert!(legs_btn_r.right() + 2.0 <= fit_r.left() || legs_btn_r.bottom() <= fit_r.top(), "toolbar overlap: {legs_btn_r:?} vs {fit_r:?}");

        click_pos(&mut state, bands[2].center(), 1.0);
        click_pos(&mut state, bands[2].center(), 1.08);
        assert_eq!(state.isolated_part, Some(2));
        let texts = run(&mut state, 1.2, vec![]);
        assert!(texts.iter().any(|t| t == "Inspecting part"));
        assert!(texts.iter().any(|t| t.contains("Legs and feet") && t.contains("Artist 3")));
        assert!(texts.iter().any(|t| t.contains("1024 × 1216 px")));

        // Double-clicking the isolated preview returns to Full.
        let iso_art = ctx.data(|d| d.get_temp::<LastRevealArtRect>(egui::Id::unique("corpse-last-reveal-art-rect"))).unwrap().0;
        click_pos(&mut state, iso_art.center(), 2.0);
        click_pos(&mut state, iso_art.center(), 2.08);
        assert_eq!(state.isolated_part, None);

        // Button selects Head (192 px); stepping curtain back to 1. Head clears isolation.
        let head_btn = crate::komaphone_workspace::control_rect(&ctx, "corpse.inspect.0").unwrap().center();
        click_pos(&mut state, head_btn, 2.8);
        assert_eq!(state.isolated_part, Some(0));
        let head_texts = run(&mut state, 2.9, vec![]);
        assert!(head_texts.iter().any(|t| t.contains("1024 × 192 px")));
        let curtain_head = crate::komaphone_workspace::control_rect(&ctx, "corpse.reveal.head").unwrap().center();
        click_pos(&mut state, curtain_head, 3.6);
        assert_eq!(state.visible_parts, 1);
        assert_eq!(state.isolated_part, None);
    }
}
