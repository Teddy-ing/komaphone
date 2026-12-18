//! Read-only Animation references and whole-animation reveal playback. Drawing
//! timelapse is deliberately a separate K4 view, never this completed-frame clock.
use crate::{canvas::ViewXform, theme::Tokens};
use egui::{TextureId, Vec2};
use photocraft_engine::party::room::{Reference, RevealedEntry, RoomView};
use photocraft_engine::party::{GameId, MAX_ANIMATION_ROUNDS, MAX_PLAYERS, ParticipantId};
use photocraft_engine::rooms::animation::{previous_reference, reveal_chain};
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_guide_opacity() -> f32 {
    0.45
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimationUi {
    pub reference_visible: bool,
    pub onion_skin: bool,
    pub onion_opacity: f32,
    #[serde(default = "default_true")]
    pub guide_overlay: bool,
    #[serde(default = "default_guide_opacity")]
    pub guide_opacity: f32,
    pub chain: u8,
    pub frame: usize,
    pub playing: bool,
    pub fps: u8,
    pub looping: bool,
    pub show_notes: bool,
    pub game: Option<GameId>,
    #[serde(skip)]
    clock: Option<f64>,
    #[serde(skip)]
    fraction: f64,
}

impl Default for AnimationUi {
    fn default() -> Self {
        Self {
            reference_visible: true,
            onion_skin: false,
            onion_opacity: 0.3,
            guide_overlay: true,
            guide_opacity: default_guide_opacity(),
            chain: 0,
            frame: 0,
            playing: false,
            fps: 6,
            looping: true,
            show_notes: false,
            game: None,
            clock: None,
            fraction: 0.0,
        }
    }
}

impl AnimationUi {
    fn sanitize(&mut self) {
        self.onion_opacity = if self.onion_opacity.is_finite() { self.onion_opacity.clamp(0.0, 1.0) } else { 0.3 };
        self.guide_opacity = if self.guide_opacity.is_finite() { self.guide_opacity.clamp(0.0, 1.0) } else { default_guide_opacity() };
        self.fps = self.fps.clamp(1, 24);
    }

    /// A bounded view clock. Restart retains the chosen frame and settings; its
    /// first paint establishes a fresh clock instead of skipping unseen frames.
    pub fn advance(&mut self, now: f64, frame_count: usize) {
        self.sanitize();
        if frame_count == 0 || frame_count > usize::from(MAX_ANIMATION_ROUNDS) || !now.is_finite() {
            self.playing = false;
            self.clock = None;
            self.fraction = 0.0;
            return;
        }
        self.frame = self.frame.min(frame_count - 1);
        let previous = self.clock.replace(now);
        if !self.playing {
            self.fraction = 0.0;
            return;
        }
        let Some(previous) = previous else { return };
        if now < previous {
            self.fraction = 0.0;
            return;
        }
        // Stop time accumulating while the app is suspended or the view hidden.
        let elapsed = (now - previous).min(1.0);
        let frames = self.fraction + elapsed * f64::from(self.fps);
        let step = frames.floor() as usize;
        self.fraction = frames.fract();
        let next = self.frame.saturating_add(step);
        if self.looping {
            self.frame = next % frame_count;
        } else if next >= frame_count {
            self.frame = frame_count - 1;
            self.playing = false;
            self.fraction = 0.0;
        } else {
            self.frame = next;
        }
    }

    pub fn pause(&mut self) {
        self.playing = false;
        self.clock = None;
        self.fraction = 0.0;
    }
}

fn control_rect(ui: &egui::Ui, id: &str, response: &egui::Response) {
    crate::komaphone_workspace::remember(ui, id, response);
}

fn picture(ui: &mut egui::Ui, texture: (TextureId, Vec2), max_height: f32) {
    let (id, size) = texture;
    if size.x <= 0.0 || size.y <= 0.0 || !size.is_finite() {
        ui.label("The frame preview has an invalid size. Refresh the room.");
        return;
    }
    let scale = (ui.available_width().max(1.0) / size.x).min(max_height / size.y).min(1.0);
    ui.add(egui::Image::new((id, size * scale)));
}

fn labeled_opacity_slider(ui: &mut egui::Ui, label: &str, value: &mut f32) -> egui::Response {
    let label_resp = ui.label(label);
    ui.horizontal(|ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 52.0).clamp(64.0, 180.0);
        let slider = ui.add(egui::Slider::new(value, 0.0..=1.0).show_value(false)).labelled_by(label_resp.id);
        let _spin = ui.add(egui::DragValue::new(value).range(0.0..=1.0).speed(0.01).max_decimals(2)).labelled_by(label_resp.id);
        slider
    })
    .inner
}

/// Renders the previous frame beside the editable canvas when hosted in a side
/// panel. Returns an explicit copy request for the engine command seam. `can_copy`
/// must reflect both command enablement and availability of the authorized copy source
/// (the previous frame's `foreground` when present, else `image`).
pub fn reference(
    ui: &mut egui::Ui,
    state: &mut AnimationUi,
    room: &RoomView,
    actor: ParticipantId,
    texture: Option<(TextureId, Vec2)>,
    incoming_guide: Option<(TextureId, Vec2)>,
    can_copy: bool,
) -> bool {
    state.sanitize();
    let reference = match previous_reference(room, actor) {
        Ok(reference) => reference,
        Err(error) => {
            crate::komaphone_workspace::forget_rects(ui.ctx(), ["komaphone.animation.guideOverlay", "komaphone.animation.guideOpacity"]);
            ui.label(error.to_string());
            return false;
        }
    };
    ui.strong("Previous frame");
    let Some(anim_ref) = reference else {
        crate::komaphone_workspace::forget_rects(ui.ctx(), ["komaphone.animation.guideOverlay", "komaphone.animation.guideOpacity"]);
        if matches!(room.assignment.as_ref().and_then(|a| a.reference.as_ref()), Some(Reference::Missing)) {
            if room.assignment.as_ref().and_then(|a| a.background).is_some() {
                ui.label("The previous frame is missing. Continue drawing over the carried-forward background.");
            } else {
                ui.label("The previous frame is missing. Continue with your own idea.");
            }
        } else {
            ui.label("First frame · start with a blank canvas.");
        }
        return false;
    };
    let (note, guide_ref, has_foreground) = (anim_ref.note, anim_ref.guide, anim_ref.foreground.is_some());
    let show = ui.checkbox(&mut state.reference_visible, "Show previous frame");
    control_rect(ui, "komaphone.animation.reference", &show);
    if state.reference_visible {
        if let Some(texture) = texture {
            picture(ui, texture, 230.0);
        } else {
            ui.label("Loading the authorized previous frame…");
        }
    }
    let onion = ui.checkbox(&mut state.onion_skin, "Onion skin on canvas");
    control_rect(ui, "komaphone.animation.onion", &onion);
    if has_foreground {
        onion.clone().on_hover_text("Shows the previous frame's foreground over your canvas without duplicating the background.");
    }
    if state.onion_skin {
        let response = labeled_opacity_slider(ui, "Onion skin opacity", &mut state.onion_opacity);
        control_rect(ui, "komaphone.animation.onionOpacity", &response);
    }
    let copy = ui.add_enabled(can_copy, egui::Button::new("Copy previous frame"));
    control_rect(ui, "komaphone.animation.copyPrevious", &copy);
    let copy_tip = if has_foreground {
        "Add an independent editable copy of the previous frame's foreground as a new layer. The persistent background and accepted previous frame stay unchanged."
    } else {
        "Add an independent editable copy as a new layer. The accepted previous frame stays unchanged."
    };
    copy.clone().on_hover_text(copy_tip);
    ui.separator();
    ui.strong("Guide from previous artist");
    if guide_ref.is_some() {
        let guide_toggle = ui.checkbox(&mut state.guide_overlay, "Show guide overlay");
        control_rect(ui, "komaphone.animation.guideOverlay", &guide_toggle);
        if state.guide_overlay {
            let response = labeled_opacity_slider(ui, "Guide opacity", &mut state.guide_opacity);
            control_rect(ui, "komaphone.animation.guideOpacity", &response);
            if incoming_guide.is_none() {
                ui.weak("Loading guide…");
            }
        } else {
            crate::komaphone_workspace::forget_rect(ui.ctx(), "komaphone.animation.guideOpacity");
        }
    } else {
        crate::komaphone_workspace::forget_rects(ui.ctx(), ["komaphone.animation.guideOverlay", "komaphone.animation.guideOpacity"]);
        ui.weak("No guide attached");
    }
    if !note.is_empty() {
        ui.separator();
        ui.strong("Note from the previous artist");
        ui.add(egui::Label::new(note).wrap());
    }
    ui.add(egui::Label::new(egui::RichText::new("The reference, guide, and note stay outside your drawing.").weak()).wrap());
    copy.clicked()
}

pub(crate) fn onion_corners(xf: &ViewXform) -> [egui::Pos2; 4] {
    [xf.to_screen(0.0, 0.0), xf.to_screen(1536.0, 0.0), xf.to_screen(1536.0, 1024.0), xf.to_screen(0.0, 1024.0)]
}

/// Paint-only full-frame overlay following the exact document transform, including
/// flipped or rotated views and pixel aspect. Never creates editable document data.
pub fn frame_overlay(painter: &egui::Painter, xf: &ViewXform, texture: TextureId, opacity: f32) {
    let corners = onion_corners(xf);
    if !opacity.is_finite() || !corners.iter().all(|corner| corner.is_finite()) {
        return;
    }
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return;
    }
    let mut mesh = egui::Mesh::with_texture(texture);
    for (pos, uv) in corners.into_iter().zip([egui::pos2(0.0, 0.0), egui::pos2(1.0, 0.0), egui::pos2(1.0, 1.0), egui::pos2(0.0, 1.0)]) {
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color: egui::Color32::WHITE.gamma_multiply(opacity) });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paint-only overlay follows the exact document transform, including flipped or
/// rotated views and pixel aspect. It never creates editable document data.
pub fn onion_overlay(painter: &egui::Painter, state: &AnimationUi, xf: &ViewXform, texture: TextureId) {
    if !state.onion_skin {
        return;
    }
    frame_overlay(painter, xf, texture, state.onion_opacity);
}

/// Reveals the finished frames of each chain with author order and independent
/// playback controls. Returns whether the viewer explicitly enabled metadata notes;
/// the caller may issue the separately authorized notes request when needed.
pub fn reveal(ui: &mut egui::Ui, state: &mut AnimationUi, room: &RoomView, media: &mut photocraft_engine::rooms::media::RoomMedia) -> bool {
    state.sanitize();
    let game = room.reveal.first().map(|entry| match entry {
        RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment.id.game,
    });
    if state.game != game {
        state.game = game;
        state.chain = 0;
        state.frame = 0;
        state.show_notes = false;
        state.pause();
    }
    if usize::from(state.chain) >= room.members.len() {
        state.chain = 0;
    }
    let tokens = Tokens::get(ui.ctx());
    let row_right = ui.max_rect().right();
    let chain_row = ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
        for (chain, member) in room.members.iter().enumerate().take(MAX_PLAYERS) {
            let selected = usize::from(state.chain) == chain;
            let response = ui.add(
                egui::Button::new(egui::RichText::new(format!("{}’s chain", member.participant.display_name)).size(12.0).color(if selected {
                    tokens.primary_text
                } else {
                    tokens.text
                }))
                .fill(if selected { tokens.primary_bg } else { tokens.field })
                .stroke(egui::Stroke::new(1.0, if selected { tokens.accent_border } else { tokens.field_border }))
                .corner_radius(egui::CornerRadius::same(4))
                .min_size(egui::vec2(0.0, 26.0)),
            );
            control_rect(ui, &format!("komaphone.animation.chain.{chain}"), &response);
            if response.clicked() && !selected {
                state.chain = chain as u8;
                state.frame = 0;
                state.pause();
            }
        }
        ui.cursor().left()
    });
    for stale in room.members.len()..MAX_PLAYERS {
        crate::komaphone_workspace::forget_rect(ui.ctx(), &format!("komaphone.animation.chain.{stale}"));
    }
    let entries = match reveal_chain(room, state.chain) {
        Ok(entries) => entries,
        Err(error) => {
            state.pause();
            ui.label(error.to_string());
            return false;
        }
    };
    let ready = entries.iter().all(|entry| match entry {
        RevealedEntry::Artwork { image, .. } => media.has_image(image.hash) || crate::komaphone_game_view::texture(ui.ctx(), image.hash).is_some(),
        RevealedEntry::Missing { .. } => true,
    });
    if !ready {
        state.pause();
    }
    let now = ui.input(|input| input.time);
    state.advance(now, entries.len());
    if let Some(entry) = entries.get(state.frame) {
        let assignment = match entry {
            RevealedEntry::Artwork { assignment, .. } | RevealedEntry::Missing { assignment, .. } => assignment,
        };
        let artist = room
            .members
            .iter()
            .find(|member| member.participant.id == assignment.player)
            .map_or("Unknown artist", |member| member.participant.display_name.as_str());
        let caption = format!("Frame {} of {} · {}", state.frame + 1, entries.len(), artist);
        let right_min_x = (chain_row.inner + 12.0).min(row_right);
        let right_rect =
            egui::Rect::from_min_max(egui::pos2(right_min_x, chain_row.response.rect.top()), egui::pos2(row_right, chain_row.response.rect.bottom()));
        if chain_row.response.rect.height() <= 34.0 && right_rect.width() >= 140.0 {
            ui.scope_builder(egui::UiBuilder::new().max_rect(right_rect).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                ui.label(egui::RichText::new(caption).size(12.5).color(tokens.text_dim));
            });
        } else {
            ui.add_space(2.0);
            ui.label(egui::RichText::new(caption).size(12.5).color(tokens.text_dim));
        }
    }
    if !ready {
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Loading this animation’s saved frames before playback…").small().color(tokens.text_dim));
    }
    ui.add_space(8.0);

    let avail_h = ui.available_height();
    let stage_h = if avail_h.is_finite() { (avail_h - 150.0).clamp(220.0, 680.0) } else { 420.0 };
    let stage_w = ui.available_width().max(1.0);
    let (stage_rect, _) = ui.allocate_exact_size(egui::vec2(stage_w, stage_h), egui::Sense::hover());
    let painter = ui.painter_at(stage_rect);
    painter.rect(stage_rect, egui::CornerRadius::same(4), tokens.card, egui::Stroke::new(1.0, tokens.card_border), egui::StrokeKind::Inside);
    let inner = stage_rect.shrink(10.0);
    if inner.width() > 2.0 && inner.height() > 2.0 {
        painter.rect_filled(inner, egui::CornerRadius::same(2), tokens.canvas);
    }

    if let Some(entry) = entries.get(state.frame) {
        match entry {
            RevealedEntry::Artwork { image, .. } => {
                if let Some((id, size)) = crate::komaphone_game_view::texture_or_decode(media, ui.ctx(), image.hash) {
                    if size.x > 0.0 && size.y > 0.0 && size.is_finite() && inner.width() > 2.0 && inner.height() > 2.0 {
                        let scale = (inner.width() / size.x).min(inner.height() / size.y).min(1.0);
                        let art_rect = egui::Rect::from_center_size(inner.center(), size * scale);
                        painter.image(id, art_rect, egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
                        painter.rect_stroke(art_rect, 0.0, egui::Stroke::new(1.0, tokens.card_border), egui::StrokeKind::Outside);
                    } else {
                        ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)), |ui| {
                            ui.label("The frame preview has an invalid size. Refresh the room.");
                        });
                    }
                } else {
                    ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)), |ui| {
                        ui.label(egui::RichText::new("Loading the revealed frame…").color(tokens.text_dim));
                    });
                }
            }
            RevealedEntry::Missing { reason, .. } => {
                ui.scope_builder(egui::UiBuilder::new().max_rect(inner).layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)), |ui| {
                    egui::Frame::NONE
                        .fill(tokens.card)
                        .stroke(egui::Stroke::new(1.0, tokens.card_border))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(16.0)
                        .show(ui, |ui| {
                            ui.strong("Missing frame");
                            ui.label(reason);
                        });
                });
            }
        }
    }

    ui.add_space(8.0);
    egui::Frame::NONE
        .fill(tokens.card)
        .stroke(egui::Stroke::new(1.0, tokens.card_border))
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(1.0));
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let play_label = if state.playing { "Pause animation" } else { "Play animation" };
                let play = ui.add_enabled(
                    ready,
                    egui::Button::new(egui::RichText::new(play_label).strong().size(12.0).color(if ready { tokens.primary_text } else { tokens.text_dim }))
                        .fill(if ready { tokens.primary_bg } else { tokens.field })
                        .stroke(egui::Stroke::new(1.0, if ready { tokens.accent_border } else { tokens.field_border }))
                        .corner_radius(egui::CornerRadius::same(4))
                        .min_size(egui::vec2(0.0, 26.0)),
                );
                control_rect(ui, "komaphone.animation.play", &play);
                if play.clicked() {
                    if state.playing {
                        state.pause();
                    } else {
                        if !state.looping && state.frame == entries.len().saturating_sub(1) {
                            state.frame = 0;
                        }
                        state.playing = true;
                        state.clock = Some(now);
                    }
                }
                let looping = ui.checkbox(&mut state.looping, "Loop");
                control_rect(ui, "komaphone.animation.loop", &looping);
                let speed = ui.add(egui::Slider::new(&mut state.fps, 1..=24).text("frames / second"));
                control_rect(ui, "komaphone.animation.speed", &speed);
                let scrub = ui.add(
                    egui::Slider::new(&mut state.frame, 0..=entries.len().saturating_sub(1))
                        .text("Frame")
                        .custom_formatter(|value, _| format!("{}", (value as u32).saturating_add(1))),
                );
                control_rect(ui, "komaphone.animation.frame", &scrub);
                if scrub.changed() {
                    state.pause();
                }
                let notes = ui.checkbox(&mut state.show_notes, "Open handoff notes");
                control_rect(ui, "komaphone.animation.notes", &notes);
            });
        });
    if state.playing {
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(1.0 / f64::from(state.fps)));
    }
    ui.add_space(4.0);
    ui.collapsing("Frame order and credits", |ui| {
        for entry in &entries {
            let (assignment, missing) = match entry {
                RevealedEntry::Artwork { assignment, .. } => (assignment, false),
                RevealedEntry::Missing { assignment, .. } => (assignment, true),
            };
            let artist = room
                .members
                .iter()
                .find(|member| member.participant.id == assignment.player)
                .map_or("Unknown artist", |member| member.participant.display_name.as_str());
            ui.label(format!("{} · {}{}", u16::from(assignment.id.round) + 1, artist, if missing { " · missing" } else { "" }));
        }
    });
    state.show_notes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_uses_completed_frame_clock_and_stops_or_loops() {
        let mut state = AnimationUi { playing: true, looping: false, ..Default::default() };
        state.advance(10.0, 4);
        state.advance(10.5, 4);
        assert_eq!(state.frame, 3);
        state.advance(10.7, 4);
        assert_eq!(state.frame, 3);
        assert!(!state.playing);
        state.looping = true;
        state.playing = true;
        state.advance(11.2, 4);
        assert_eq!(state.frame, 2);
        state.pause();
        state.advance(100.0, 4);
        assert_eq!(state.frame, 2);
    }

    #[test]
    fn restart_retains_frame_and_speed_without_accumulating_hidden_time() {
        let state = AnimationUi { frame: 2, fps: 12, playing: true, ..Default::default() };
        let json = serde_json::to_vec(&state).unwrap();
        let mut restored: AnimationUi = serde_json::from_slice(&json).unwrap();
        restored.advance(999_999.0, 6);
        assert_eq!((restored.frame, restored.fps), (2, 12));
        restored.advance(999_999.25, 6);
        assert_eq!(restored.frame, 5);
    }

    #[test]
    fn malformed_state_and_empty_or_excessive_chains_are_bounded() {
        let mut state = AnimationUi { frame: usize::MAX, fps: 0, playing: true, onion_opacity: f32::NAN, guide_opacity: f32::INFINITY, ..Default::default() };
        state.advance(1.0, 3);
        assert_eq!((state.frame, state.fps, state.onion_opacity, state.guide_opacity), (2, 1, 0.3, 0.45));
        assert!(AnimationUi::default().guide_overlay);
        // Up to MAX_ANIMATION_ROUNDS (32) frames play normally; 33 stops.
        state.pause();
        state.frame = 0;
        state.fps = 10;
        state.playing = true;
        state.advance(10.0, usize::from(MAX_ANIMATION_ROUNDS));
        state.advance(10.5, usize::from(MAX_ANIMATION_ROUNDS));
        assert!(state.playing);
        assert_eq!(state.frame, 5);
        state.advance(11.0, usize::from(MAX_ANIMATION_ROUNDS) + 1);
        assert!(!state.playing);
        state.playing = true;
        state.advance(f64::NAN, 3);
        assert!(!state.playing);
        state.advance(2.0, 0);
        state.advance(3.0, usize::MAX);
        assert!(!state.playing);
        state.playing = true;
        state.advance(5.0, 3);
        state.advance(4.0, 3);
        assert_eq!(state.frame, 2);
    }
}
#[test]
fn onion_skin_follows_document_corners_under_rotation_flip_and_aspect() {
    for (zoom, rotation, flip, aspect) in [(0.25, 0.0, false, 1.0), (2.0, 90.0, false, 1.0), (0.5, 27.0, true, 1.4)] {
        let xf = ViewXform {
            rect: egui::Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(800.0, 600.0)),
            zoom,
            center: [768.0, 512.0],
            flip,
            rotation,
            aspect,
        };
        for (corner, expected) in onion_corners(&xf).into_iter().zip([[0.0, 0.0], [1536.0, 0.0], [1536.0, 1024.0], [0.0, 1024.0]]) {
            let actual = xf.to_doc(corner);
            assert!((actual[0] - expected[0]).abs() < 0.002);
            assert!((actual[1] - expected[1]).abs() < 0.002);
        }
    }
}
