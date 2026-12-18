//! Optional Animation handoff Guide layer stored as a sidecar `DocState` completely
//! outside the assigned art `Document` (`E5`). Guide pixels never enter `local_replay`,
//! `local_projects` art checkpoints, `Submission.assets`, `Submission.checkpoint`,
//! `GalleryBundle`, `Temp`, `Remix`, or any `File > Save` / `Export` / `flatten` path.
use std::sync::Arc;

use photocraft_doc::{ColorMode, DocId, Document, Layer, LayerContent, SampleType, Size};
use photocraft_party::room::Phase;
use photocraft_party::{ANIMATION_HEIGHT, ANIMATION_WIDTH, AssignmentId, Mode, ProjectId, RoomId};
use photocraft_raster::Surface;

use crate::{DocState, EngineError, Result, Session};

pub(crate) const BLOCKED_MSG: &str = "Exit Guide layer before using this command";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EligibleAssignment {
    pub(crate) room: RoomId,
    pub(crate) assignment: AssignmentId,
    pub(crate) project: ProjectId,
    pub(crate) is_final_round: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuideRoute {
    Swap,
    PassThrough,
    Block,
}

type GuideRgba8 = (u32, u32, Arc<[u8]>);

pub(crate) struct AnimationGuide {
    pub(crate) room: RoomId,
    pub(crate) assignment: AssignmentId,
    pub(crate) project: ProjectId,
    pub(crate) doc: DocState,
    pub(crate) editing: bool,
    pub(crate) visible: bool,
    pub(crate) saved_revision: u64,
    pub(crate) pending_save_revision: Option<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) failed_save_revision: Option<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    failed_save_error: Option<String>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    encode_attempts: usize,
    cached_revision: Option<u64>,
    cached_has_content: bool,
    cached_rgba8: Option<Arc<[u8]>>,
}

impl AnimationGuide {
    pub(crate) fn new(room: RoomId, assignment: AssignmentId, project: ProjectId, doc: DocState) -> Self {
        let initial_rev = doc.revision;
        let mut guide = Self {
            room,
            assignment,
            project,
            doc,
            editing: false,
            visible: true,
            saved_revision: initial_rev,
            pending_save_revision: None,
            #[cfg(not(target_arch = "wasm32"))]
            failed_save_revision: None,
            #[cfg(not(target_arch = "wasm32"))]
            failed_save_error: None,
            #[cfg(all(test, not(target_arch = "wasm32")))]
            encode_attempts: 0,
            cached_revision: None,
            cached_has_content: false,
            cached_rgba8: None,
        };
        guide.refresh_content_flag();
        guide
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.doc.revision != self.saved_revision && self.pending_save_revision != Some(self.doc.revision)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn is_dirty_unfailed(&self) -> bool {
        self.is_dirty() && self.failed_save_revision != Some(self.doc.revision)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn current_save_error(&self) -> Option<&str> {
        if self.failed_save_revision == Some(self.doc.revision) && self.doc.revision != self.saved_revision { self.failed_save_error.as_deref() } else { None }
    }

    pub(crate) fn has_content(&self) -> bool {
        self.cached_has_content
    }

    pub(crate) fn refresh_content_flag(&mut self) {
        if self.cached_revision == Some(self.doc.revision) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.failed_save_revision.is_some_and(|failed| failed != self.doc.revision) {
            self.failed_save_revision = None;
            self.failed_save_error = None;
        }
        self.cached_has_content = document_has_alpha(&self.doc.doc);
        self.cached_revision = Some(self.doc.revision);
        self.cached_rgba8 = None;
    }

    pub(crate) fn try_rgba8(&mut self) -> std::result::Result<Option<GuideRgba8>, String> {
        self.refresh_content_flag();
        if !self.cached_has_content {
            return Ok(None);
        }
        if let Some(cached) = self.cached_rgba8.as_ref() {
            return Ok(Some((self.doc.doc.size.width, self.doc.doc.size.height, Arc::clone(cached))));
        }
        let mut composite = photocraft_compose::flatten(&self.doc.doc);
        photocraft_party::canonical_color::to_srgb(&self.doc.doc, &mut composite.px).map_err(|e| e.to_string())?;
        let rendered = composite.to_rgba8();
        let (width, height) = (rendered.width, rendered.height);
        let pixels: Arc<[u8]> = Arc::from(rendered.pixels);
        self.cached_rgba8 = Some(Arc::clone(&pixels));
        Ok(Some((width, height, pixels)))
    }

    pub(crate) fn rgba8(&mut self) -> Option<(u32, u32, Arc<[u8]>)> {
        self.try_rgba8().ok().flatten()
    }
}

const GUIDE_CANVAS_TILES_X: i32 = (ANIMATION_WIDTH as i32) / photocraft_geom::TILE_SIZE;
const GUIDE_CANVAS_TILES_Y: i32 = (ANIMATION_HEIGHT as i32) / photocraft_geom::TILE_SIZE;
const _: () = assert!(
    (ANIMATION_WIDTH as usize).is_multiple_of(photocraft_geom::TILE_SIZE as usize)
        && (ANIMATION_HEIGHT as usize).is_multiple_of(photocraft_geom::TILE_SIZE as usize)
);

fn tile_intersects_guide_canvas(coord: &photocraft_geom::TileCoord) -> bool {
    coord.tx >= 0 && coord.ty >= 0 && coord.tx < GUIDE_CANVAS_TILES_X && coord.ty < GUIDE_CANVAS_TILES_Y
}

fn document_has_alpha(doc: &Document) -> bool {
    let mut stack: Vec<&Layer> = doc.layers.iter().collect();
    while let Some(layer) = stack.pop() {
        if !layer.visible || layer.opacity <= 0.0 {
            continue;
        }
        match &layer.content {
            LayerContent::Group(group) => stack.extend(group.children.iter()),
            LayerContent::Raster(surface) => {
                let fmt = surface.format();
                if fmt == photocraft_color::PixelFormat::RGBA8 {
                    for (coord, tile) in surface.tiles() {
                        if !tile_intersects_guide_canvas(coord) {
                            continue;
                        }
                        let Ok(bytes) = tile.try_bytes() else {
                            return true;
                        };
                        if bytes.as_chunks::<4>().0.iter().any(|px| px[3] > 0) {
                            return true;
                        }
                    }
                } else if surface.tiles().any(|(coord, _)| tile_intersects_guide_canvas(coord)) {
                    return true;
                }
            }
            _ => return true,
        }
    }
    false
}

pub(crate) fn new_empty_doc_state(session: &Session) -> DocState {
    let mut doc = Document::new("Guide", Size { width: ANIMATION_WIDTH, height: ANIMATION_HEIGHT }, ColorMode::Rgb, SampleType::U8);
    while session.documents().iter().any(|st| st.doc.id == doc.id)
        || session.local_projects.owns_document(doc.id)
        || session.animation_guide.as_ref().is_some_and(|g| g.doc.doc.id == doc.id)
    {
        doc.id = DocId::fresh();
    }
    doc.icc_profile = Some(photocraft_cms::Builtin::Srgb.profile().to_bytes());
    doc.layers.push(Layer::raster("Guide", doc.pixel_format()));
    let mut st = DocState::new(doc, None);
    let perf = &session.prefs().performance;
    st.history.max_states = perf.history_states.max(1) as usize;
    st.history.max_bytes = perf.history_cap_bytes();
    st.history.non_linear = session.prefs().history_options.allow_non_linear_history;
    st
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn decode_canonical_guide_rgba8(png_bytes: &[u8]) -> std::result::Result<Vec<u8>, String> {
    use image::{ColorType, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
    if png_bytes.is_empty() || png_bytes.len() as u64 > photocraft_party::MAX_GUIDE_BYTES {
        return Err("Animation guide PNG exceeds the 8 MiB limit or is empty".into());
    }
    let mut reader = ImageReader::with_format(std::io::Cursor::new(png_bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(ANIMATION_WIDTH);
    limits.max_image_height = Some(ANIMATION_HEIGHT);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|e| format!("Cannot read saved guide image: {e}"))?;
    if decoder.dimensions() != (ANIMATION_WIDTH, ANIMATION_HEIGHT) || decoder.color_type() != ColorType::Rgba8 {
        return Err("Animation guide must be a canonical 1536 × 1024 RGBA8 PNG".into());
    }
    let decoded = DynamicImage::from_decoder(decoder).map_err(|e| format!("Cannot decode saved guide image: {e}"))?.into_rgba8();
    Ok(decoded.into_raw())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn doc_state_from_png(session: &Session, png_bytes: &[u8]) -> std::result::Result<DocState, String> {
    let rgba = decode_canonical_guide_rgba8(png_bytes)?;
    let mut st = new_empty_doc_state(session);
    if !rgba_has_alpha(&rgba) {
        return Ok(st);
    }
    let doc = Arc::make_mut(&mut st.doc);
    let Some(layer) = doc.layers.first_mut() else {
        return Ok(st);
    };
    let surface = crate::pixels_mut(layer).map_err(|e| e.to_string())?;
    let width = ANIMATION_WIDTH as usize;
    let width_i32 = ANIMATION_WIDTH as i32;
    let mut row = Vec::with_capacity(width * 4);
    for (y, pixels) in rgba.chunks_exact(width * 4).enumerate() {
        if pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
            continue;
        }
        row.clear();
        row.extend(pixels.iter().map(|&sample| f32::from(sample) / 255.0));
        let y_i32 = i32::try_from(y).map_err(|_| "Guide row exceeds canvas".to_string())?;
        surface
            .try_write_region(photocraft_geom::Rect::new(0, y_i32, width_i32, y_i32 + 1), &row)
            .map_err(|e| format!("Cannot load guide layer pixels: {e}"))?;
    }
    Ok(st)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn rgba_has_alpha(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn encode_canonical_guide_png(rgba: &[u8]) -> std::result::Result<Vec<u8>, String> {
    use image::{ExtendedColorType, ImageEncoder};
    let expected = usize::try_from(u64::from(ANIMATION_WIDTH) * u64::from(ANIMATION_HEIGHT) * 4).map_err(|_| "Guide size overflow".to_string())?;
    if rgba.len() != expected {
        return Err("Guide pixel buffer length mismatch".into());
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(rgba, ANIMATION_WIDTH, ANIMATION_HEIGHT, ExtendedColorType::Rgba8)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > photocraft_party::MAX_GUIDE_BYTES {
        return Err("Animation guide PNG exceeds the 8 MiB limit; simplify the guide before submitting".into());
    }
    Ok(bytes)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn encode_guide_state(guide: &mut AnimationGuide) -> std::result::Result<Vec<u8>, String> {
    #[cfg(test)]
    {
        guide.encode_attempts = guide.encode_attempts.saturating_add(1);
    }
    let Some((_, _, rgba)) = guide.try_rgba8()? else {
        return Ok(Vec::new());
    };
    encode_canonical_guide_png(&rgba)
}

pub(crate) fn eligible_assignment(session: &Session) -> Option<EligibleAssignment> {
    if session.guide_swap_active {
        return None;
    }
    let room = session.rooms.status.room.as_ref()?;
    if !matches!(room.mode, Mode::Animation { .. }) || room.phase != Phase::Drawing {
        return None;
    }
    let rounds = room.mode.rounds(room.members.len()).ok()?;
    let assignment = room.assignment.as_ref()?;
    let actor = session.rooms.status.profile.as_ref()?.id;
    if assignment.submitted || assignment.assignment.player != actor || assignment.assignment.id.round != room.round || assignment.assignment.id.round >= rounds
    {
        return None;
    }
    let active = session.active()?;
    if session.local_projects.status(active.doc.id).project != Some(assignment.assignment.project) {
        return None;
    }
    if session.room_active_edit_refusal().is_some() {
        return None;
    }
    Some(EligibleAssignment {
        room: room.id,
        assignment: assignment.assignment.id,
        project: assignment.assignment.project,
        is_final_round: assignment.assignment.id.round.saturating_add(1) >= rounds,
    })
}

pub(crate) fn classify_command(id: &str, journal: bool) -> GuideRoute {
    match id {
        "paint.stroke"
        | "paint.pencil"
        | "paint.brush"
        | "paint.bucket"
        | "paint.setSymmetry"
        | "paint.symmetryDisable"
        | "edit.undo"
        | "edit.redo"
        | "edit.toggleLastState"
        | "edit.clear"
        | "edit.fill"
        | "edit.fillForeground"
        | "edit.fillBackground"
        | "edit.fillForegroundPreserve"
        | "edit.fillBackgroundPreserve"
        | "edit.stroke"
        | "select.all"
        | "select.deselect"
        | "select.nothing"
        | "select.inverse"
        | "select.rect"
        | "select.lasso"
        | "select.magneticLasso"
        | "select.magicWand"
        | "select.reselect"
        | "select.grow"
        | "select.similar"
        | "select.transformSelection"
        | "history.undo"
        | "history.redo"
        | "history.stepBackward"
        | "history.stepForward"
        | "history.clear"
        | "history.selectState"
        | "history.deleteState" => return GuideRoute::Swap,
        "edit.transform"
        | "edit.transform.flipHorizontal"
        | "edit.transform.flipVertical"
        | "edit.transform.rotate180"
        | "edit.transform.rotate90Ccw"
        | "edit.transform.rotate90Cw" => return GuideRoute::Swap,
        _ if id.starts_with("select.modify.") => return GuideRoute::Swap,
        "komaphone.animation.setGuideMode" | "komaphone.animation.setGuideVisible" | "komaphone.animation.clearGuide" | "paint.eyedropper" => {
            return GuideRoute::PassThrough;
        }
        "komaphone.animation.copyPrevious"
        | "edit.copyMerged"
        | "edit.paste"
        | "edit.copy"
        | "edit.cut"
        | "edit.transform.again"
        | "brush.defineFromSelection" => {
            return GuideRoute::Block;
        }
        _ => {}
    }
    if id.starts_with("edit.pasteSpecial.")
        || id.starts_with("komaphone.corpse.")
        || id.starts_with("file.")
        || id.starts_with("image.")
        || id.starts_with("layer.")
        || id.starts_with("layerComp.")
        || id.starts_with("type.")
        || id.starts_with("vector.")
        || id.starts_with("path.")
        || id.starts_with("channel.")
        || id.starts_with("mode.")
        || id.starts_with("filter.")
        || id.starts_with("adjust.")
        || id.starts_with("smartObject.")
        || id.starts_with("slice.")
        || id.starts_with("timeline.")
        || id.starts_with("video.")
        || id.starts_with("actions.")
        || id.starts_with("automate.")
        || id.starts_with("select.")
        || id.starts_with("selection.")
        || id.starts_with("history.")
    {
        return GuideRoute::Block;
    }
    if id.starts_with("komaphone.")
        || id.starts_with("tool.")
        || id.starts_with("tools.")
        || id.starts_with("view.")
        || id.starts_with("window.")
        || id.starts_with("panel.")
        || id.starts_with("workspace.")
        || id.starts_with("prefs.")
        || id.starts_with("brush.")
        || id.starts_with("swatch.")
        || id.starts_with("swatches.")
        || id.starts_with("color.")
        || id.starts_with("palette.")
        || id.starts_with("preset.")
        || id.starts_with("help.")
        || id.starts_with("app.")
        || id.starts_with("info.")
        || id.starts_with("ui.")
    {
        return GuideRoute::PassThrough;
    }
    if journal { GuideRoute::Block } else { GuideRoute::PassThrough }
}

struct GuideSwapGuard<'a> {
    session: &'a mut Session,
    active_idx: usize,
    guide: Option<Box<AnimationGuide>>,
    saved_replay_enabled: bool,
    saved_recording: Option<(usize, usize)>,
    saved_journal_len: usize,
}

impl Drop for GuideSwapGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut guide) = self.guide.take() {
            if let Some(slot) = self.session.docs.get_mut(self.active_idx) {
                std::mem::swap(slot, &mut guide.doc);
            }
            if guide.doc.active_layer.is_none_or(|id| guide.doc.doc.layer(id).is_none()) {
                guide.doc.active_layer = guide.doc.doc.top_layer();
            }
            guide.refresh_content_flag();
            self.session.animation_guide = Some(guide);
        }
        self.session.guide_swap_active = false;
        self.session.local_replay.set_enabled_for_swap(self.saved_replay_enabled);
        self.session.actions.recording = self.saved_recording;
        self.session.journal.truncate(self.saved_journal_len);
    }
}

impl Session {
    pub(crate) fn guide_matches_active_doc(&self, guide: &AnimationGuide) -> bool {
        if self.guide_swap_active {
            return false;
        }
        let Some(active) = self.active() else { return false };
        if self.local_projects.status(active.doc.id).project != Some(guide.project) {
            return false;
        }
        let Some(room) = self.rooms.status.room.as_ref() else { return false };
        if room.id != guide.room || !matches!(room.mode, Mode::Animation { .. }) {
            return false;
        }
        room.assignment.as_ref().is_some_and(|a| a.assignment.id == guide.assignment && a.assignment.project == guide.project)
    }

    pub fn animation_guide_eligible(&self) -> bool {
        eligible_assignment(self).is_some_and(|e| !e.is_final_round)
    }

    pub fn animation_guide_is_final_round(&self) -> bool {
        eligible_assignment(self).is_some_and(|e| e.is_final_round)
    }

    pub fn animation_guide_editing(&self) -> bool {
        !self.guide_swap_active
            && self.animation_guide.as_ref().is_some_and(|g| g.editing && self.guide_matches_active_doc(g))
            && self.animation_guide_eligible()
    }

    pub fn animation_guide_visible(&self) -> bool {
        self.animation_guide.as_ref().is_some_and(|g| g.visible && self.guide_matches_active_doc(g))
    }

    pub fn animation_guide_has_content(&self) -> bool {
        self.animation_guide.as_ref().is_some_and(|g| g.has_content() && self.guide_matches_active_doc(g))
    }

    pub fn animation_guide_revision(&self) -> Option<u64> {
        self.animation_guide.as_ref().filter(|g| self.guide_matches_active_doc(g)).map(|g| g.doc.revision)
    }

    /// Returns `(1536, 1024, Arc<[u8]>)` RGBA8 overlay bytes cached per `doc.revision`,
    /// or `None` when no guide is active or the guide layer is completely transparent.
    pub fn animation_guide_rgba8(&mut self) -> Option<(u32, u32, Arc<[u8]>)> {
        let matches = self.animation_guide.as_ref().is_some_and(|g| self.guide_matches_active_doc(g));
        if !matches {
            return None;
        }
        self.animation_guide.as_mut().and_then(|g| g.rgba8())
    }

    pub fn animation_guide_doc(&self) -> Option<&DocState> {
        self.animation_guide.as_ref().filter(|g| self.guide_matches_active_doc(g)).map(|g| &g.doc)
    }

    pub(crate) fn active_or_guide_doc(&self) -> Option<&DocState> {
        if self.animation_guide_editing() { self.animation_guide.as_ref().map(|g| &g.doc) } else { self.active() }
    }

    pub(crate) fn guide_disabled_reason(&self, id: &str, journal: bool) -> Option<Option<String>> {
        if !self.animation_guide_editing() {
            return None;
        }
        match classify_command(id, journal) {
            GuideRoute::Block => Some(Some(BLOCKED_MSG.into())),
            GuideRoute::PassThrough => None,
            GuideRoute::Swap => {
                let guide = self.animation_guide.as_ref()?;
                let reason = match id {
                    "edit.undo" | "history.undo" | "history.stepBackward" => (!guide.doc.history.can_undo()).then(|| "nothing to undo".into()),
                    "edit.redo" | "history.redo" | "history.stepForward" => (!guide.doc.history.can_redo()).then(|| "nothing to redo".into()),
                    "edit.toggleLastState" => (!guide.doc.history.can_undo() && !guide.doc.history.can_redo()).then(|| "nothing to undo or redo".into()),
                    "select.deselect" | "select.nothing" | "select.inverse" | "select.transformSelection" | "select.grow" | "select.similar" => {
                        guide.doc.doc.selection.is_none().then(|| "no selection".into())
                    }
                    _ if id.starts_with("select.modify.") => guide.doc.doc.selection.is_none().then(|| "no selection".into()),
                    _ => None,
                };
                Some(reason)
            }
        }
    }

    pub(crate) fn with_guide_swapped<R>(&mut self, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        if self.guide_swap_active {
            return None;
        }
        let active_idx = self.active?;
        if active_idx >= self.docs.len() {
            return None;
        }
        let mut guide = self.animation_guide.take()?;
        let Some(slot) = self.docs.get_mut(active_idx) else {
            self.animation_guide = Some(guide);
            return None;
        };
        std::mem::swap(slot, &mut guide.doc);
        let saved_replay_enabled = self.local_replay.set_enabled_for_swap(false);
        let saved_recording = self.actions.recording.take();
        let saved_journal_len = self.journal.len();
        self.guide_swap_active = true;
        let guard = GuideSwapGuard { session: self, active_idx, guide: Some(guide), saved_replay_enabled, saved_recording, saved_journal_len };
        let result = f(guard.session);
        drop(guard);
        Some(result)
    }

    /// Begin a live `paint.stroke` or `paint.pencil` targeting the Animation guide sidecar
    /// when `animation_guide_editing()` is true. The returned `LiveStroke` binds to the
    /// guide document's `(DocId, revision)` and commits via `offer_live_stroke` + `execute`.
    pub fn begin_guide_live_stroke(&mut self, cmd: &str, params: &serde_json::Value) -> Result<crate::brush_cmds::LiveStroke> {
        if !self.animation_guide_editing() {
            return Err(EngineError::Other("Enable Guide layer editing before starting a guide live stroke".into()));
        }
        self.with_guide_swapped(|s| crate::brush_cmds::LiveStroke::begin_with(s, cmd, params))
            .ok_or_else(|| EngineError::Other("Guide layer is unavailable".into()))?
    }

    pub(crate) fn ensure_animation_guide(&mut self) -> Result<EligibleAssignment> {
        let eligible =
            eligible_assignment(self).ok_or_else(|| EngineError::Other("Guide layer is available only during an active Animation drawing round".into()))?;
        if eligible.is_final_round {
            return Err(EngineError::Other("Guide layer is unavailable on the final Animation round".into()));
        }
        let matches =
            self.animation_guide.as_ref().is_some_and(|g| g.room == eligible.room && g.assignment == eligible.assignment && g.project == eligible.project);
        if !matches {
            self.flush_animation_guide_best_effort();
            let doc = new_empty_doc_state(self);
            self.animation_guide = Some(Box::new(AnimationGuide::new(eligible.room, eligible.assignment, eligible.project, doc)));
        }
        Ok(eligible)
    }

    pub(crate) fn attach_loaded_animation_guide(&mut self, project: ProjectId, png_bytes: Option<Vec<u8>>) {
        let Some(eligible) = eligible_assignment(self) else {
            return;
        };
        if eligible.project != project || eligible.is_final_round {
            return;
        }
        if self.animation_guide.as_ref().is_some_and(|g| g.project == project && (g.doc.revision != g.saved_revision || g.pending_save_revision.is_some())) {
            return;
        }
        let Some(bytes) = png_bytes else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        match doc_state_from_png(self, &bytes) {
            Ok(doc) => {
                self.animation_guide = Some(Box::new(AnimationGuide::new(eligible.room, eligible.assignment, eligible.project, doc)));
            }
            Err(error) => {
                self.local_projects.notice = Some(format!("Saved animation guide could not be loaded: {error}"));
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = bytes;
    }

    pub(crate) fn set_animation_guide_mode(&mut self, enabled: Option<bool>) -> Result<bool> {
        let current = self.animation_guide_editing();
        let target = enabled.unwrap_or(!current);
        if target {
            self.ensure_animation_guide()?;
            if let Some(guide) = self.animation_guide.as_mut() {
                guide.editing = true;
                guide.visible = true;
            }
            self.clear_live_stroke();
            Ok(true)
        } else {
            if let Some(guide) = self.animation_guide.as_mut() {
                guide.editing = false;
            }
            self.clear_live_stroke();
            self.flush_animation_guide_best_effort();
            Ok(false)
        }
    }

    pub(crate) fn set_animation_guide_visible(&mut self, visible: bool) -> Result<bool> {
        let matches = self.animation_guide.as_ref().is_some_and(|g| self.guide_matches_active_doc(g));
        if matches && let Some(guide) = self.animation_guide.as_mut() {
            let was_editing = guide.editing;
            guide.visible = visible;
            if !visible && was_editing {
                guide.editing = false;
                self.clear_live_stroke();
                self.flush_animation_guide_best_effort();
            }
            Ok(visible)
        } else if visible {
            self.ensure_animation_guide()?;
            if let Some(guide) = self.animation_guide.as_mut() {
                guide.visible = true;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn clear_animation_guide(&mut self) -> Result<bool> {
        self.ensure_animation_guide()?;
        if !self.animation_guide.as_ref().is_some_and(|g| g.has_content()) {
            return Ok(false);
        }
        self.clear_live_stroke();
        let result = self
            .with_guide_swapped(|s| {
                s.edit("Clear Guide", |doc, active| {
                    let fmt = doc.pixel_format();
                    if let Some(layer) = doc.layers.first_mut()
                        && let LayerContent::Raster(surface) = &mut layer.content
                    {
                        *surface = Surface::new(fmt);
                    }
                    doc.selection = None;
                    *active = doc.top_layer();
                    Ok(())
                })
            })
            .ok_or_else(|| EngineError::Other("Guide layer is unavailable".into()))?;
        result?;
        self.flush_animation_guide_best_effort();
        Ok(true)
    }

    pub(crate) fn exit_animation_guide_editing(&mut self) {
        if let Some(guide) = self.animation_guide.as_mut() {
            guide.editing = false;
        }
        self.clear_live_stroke();
    }

    pub(crate) fn exit_and_flush_animation_guide_for(&mut self, project: ProjectId, retry_failed: bool) -> Result<()> {
        self.exit_animation_guide_editing();
        if self.animation_guide.as_ref().is_some_and(|g| g.project == project) { self.flush_animation_guide_with(retry_failed, true) } else { Ok(()) }
    }

    pub(crate) fn sync_animation_guide_after_room_change(&mut self) {
        let Some(guide) = self.animation_guide.as_ref() else {
            return;
        };
        let keep = self.rooms.status.room.as_ref().is_some_and(|room| {
            room.id == guide.room
                && matches!(room.mode, Mode::Animation { .. })
                && room.assignment.as_ref().is_some_and(|a| a.assignment.id == guide.assignment && a.assignment.project == guide.project && !a.submitted)
                && matches!(room.phase, Phase::Drawing | Phase::Transfer)
        });
        if !keep {
            self.flush_animation_guide_best_effort();
            if self.animation_guide.as_ref().is_some_and(|g| g.editing) {
                self.clear_live_stroke();
            }
            self.animation_guide = None;
        } else if !self.animation_guide_eligible()
            && let Some(guide) = self.animation_guide.as_mut()
            && guide.editing
        {
            guide.editing = false;
            self.clear_live_stroke();
            self.flush_animation_guide_best_effort();
        }
    }

    pub(crate) fn sync_animation_guide_focus(&mut self) {
        let active_matches = self.animation_guide.as_ref().is_some_and(|g| self.guide_matches_active_doc(g));
        if !active_matches
            && let Some(guide) = self.animation_guide.as_mut()
            && guide.editing
        {
            guide.editing = false;
            self.clear_live_stroke();
            self.flush_animation_guide_best_effort();
        }
    }

    pub(crate) fn clear_animation_guide_save_failure(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(guide) = self.animation_guide.as_mut() {
            guide.failed_save_revision = None;
            guide.failed_save_error = None;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn animation_guide_has_active_save(&self) -> bool {
        self.animation_guide.as_ref().is_some_and(|g| g.pending_save_revision.is_some() || g.is_dirty_unfailed())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn animation_guide_save_error(&self) -> Option<String> {
        self.animation_guide.as_ref().and_then(|g| g.current_save_error().map(str::to_string))
    }

    pub(crate) fn flush_animation_guide_best_effort(&mut self) {
        let _ = self.flush_animation_guide_with(false, false);
    }

    #[cfg(test)]
    pub(crate) fn flush_animation_guide(&mut self) -> Result<()> {
        self.flush_animation_guide_with(true, true)
    }

    fn flush_animation_guide_with(&mut self, retry_failed: bool, return_existing_error: bool) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if !self.local_projects.available() || self.guide_swap_active {
                return Ok(());
            }
            if !retry_failed && let Some(error) = self.local_projects.error.clone() {
                if self.animation_guide.as_deref().is_some_and(AnimationGuide::is_dirty) && return_existing_error {
                    return Err(EngineError::Other(error));
                }
                return Ok(());
            }
            let Some(guide) = self.animation_guide.as_mut() else {
                return Ok(());
            };
            if !guide.is_dirty() {
                return Ok(());
            }
            let revision = guide.doc.revision;
            if guide.failed_save_revision.is_some_and(|failed| failed != revision) {
                guide.failed_save_revision = None;
                guide.failed_save_error = None;
            }
            if guide.failed_save_revision == Some(revision) {
                if retry_failed {
                    guide.failed_save_revision = None;
                    guide.failed_save_error = None;
                } else if return_existing_error {
                    let msg = guide.failed_save_error.clone().unwrap_or_else(|| "Animation guide save failed".into());
                    return Err(EngineError::Other(msg));
                } else {
                    return Ok(());
                }
            }
            let project = guide.project;
            let png = match encode_guide_state(guide) {
                Ok(png) => png,
                Err(msg) => {
                    guide.failed_save_revision = Some(revision);
                    guide.failed_save_error = Some(msg.clone());
                    self.local_projects.notice = Some(format!("Animation guide save failed: {msg}"));
                    return Err(EngineError::Other(msg));
                }
            };
            guide.pending_save_revision = Some(revision);
            match self.try_save_local_guide(project, revision, png) {
                Ok(true) => {}
                Ok(false) => {
                    if let Some(guide) = self.animation_guide.as_mut()
                        && guide.pending_save_revision == Some(revision)
                    {
                        guide.pending_save_revision = None;
                    }
                    if return_existing_error {
                        return Err(EngineError::Other("Local storage is busy; retry".into()));
                    }
                }
                Err(error) => {
                    let msg = error.to_string();
                    if let Some(guide) = self.animation_guide.as_mut()
                        && guide.project == project
                    {
                        if guide.pending_save_revision == Some(revision) {
                            guide.pending_save_revision = None;
                        }
                        if guide.doc.revision == revision {
                            guide.failed_save_revision = Some(revision);
                            guide.failed_save_error = Some(msg.clone());
                        }
                    }
                    self.local_projects.notice = Some(format!("Animation guide save failed: {msg}"));
                    return Err(error);
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (retry_failed, return_existing_error);
        Ok(())
    }

    pub(crate) fn mark_animation_guide_saved(&mut self, project: ProjectId, revision: u64) {
        if let Some(guide) = self.animation_guide.as_mut()
            && guide.project == project
        {
            guide.saved_revision = guide.saved_revision.max(revision);
            if guide.pending_save_revision == Some(revision) {
                guide.pending_save_revision = None;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if guide.failed_save_revision.is_some_and(|failed| failed <= revision) {
                guide.failed_save_revision = None;
                guide.failed_save_error = None;
            }
            if guide.doc.revision == revision && self.local_projects.notice.as_deref().is_some_and(|notice| notice.starts_with("Animation guide save failed: "))
            {
                self.local_projects.notice = None;
            }
        }
    }

    pub(crate) fn mark_animation_guide_save_failed(&mut self, project: ProjectId, revision: u64, error: &str) {
        if let Some(guide) = self.animation_guide.as_mut()
            && guide.project == project
        {
            if guide.pending_save_revision == Some(revision) {
                guide.pending_save_revision = None;
            }
            #[cfg(not(target_arch = "wasm32"))]
            if revision > guide.saved_revision && guide.doc.revision == revision {
                guide.failed_save_revision = Some(revision);
                guide.failed_save_error = Some(error.to_string());
            }
            #[cfg(target_arch = "wasm32")]
            let _ = error;
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::rooms::drafts::{PrepareRequest, prepare};
    use photocraft_party::gallery::{GalleryBundle, GalleryManifest};
    use photocraft_party::room::{Action, Assignment, AssignmentView, MemberView, Room, RoomView};
    use photocraft_party::{AssetHash, DeviceId, GameId, Participant, ParticipantId};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    fn wait_prepare_done(session: &mut Session) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            session.poll_local_projects();
            if !session.local_projects.preparing_room {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for room submission prepare");
    }

    fn person(n: u8) -> Participant {
        Participant {
            id: ParticipantId::new(&format!("{:032x}", n + 1)).unwrap(),
            device: DeviceId::new(&format!("{:032x}", n + 101)).unwrap(),
            display_name: format!("Player {n}"),
        }
    }

    fn anim_room_view(round: u8, rotations: u8, project: ProjectId) -> RoomView {
        let p0 = person(0);
        let p1 = person(1);
        RoomView {
            id: RoomId::new(&"1".repeat(32)).unwrap(),
            revision: 1,
            epoch: 1,
            phase: Phase::Drawing,
            round,
            mode: Mode::Animation { rotations },
            timer_ms: None,
            moderator: p0.id,
            members: vec![MemberView { participant: p0.clone(), connected: true, ready: true }, MemberView { participant: p1, connected: true, ready: true }],
            waiting: vec![],
            paused: None,
            deadline_ms: None,
            assignment: Some(AssignmentView {
                assignment: Assignment { id: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round }, player: p0.id, project },
                submitted: false,
                reference: None,
                background: None,
            }),
            reveal: vec![],
        }
    }

    #[test]
    fn animation_guide_isolates_art_replay_undo_blocks_structural_cmds_persists_and_prepares() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("drafts.sqlite3");
        let project = ProjectId::new(&"3".repeat(32)).unwrap();

        let mut session = Session::new();
        session.enable_local_projects(db_path.clone(), Default::default()).unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();

        // 2 players × 1 rotation = 2 rounds (round 0 eligible, round 1 is final round -> disabled).
        session.rooms.status.profile = Some(person(0));
        session.rooms.status.room = Some(anim_room_view(1, 1, project));
        session.open_room_draft().unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();
        assert!(session.animation_guide_is_final_round());
        assert!(!session.animation_guide_eligible());
        assert!(!session.is_enabled("komaphone.animation.setGuideMode"));
        assert!(session.execute("komaphone.animation.setGuideMode", json!({"enabled": true})).is_err());

        // Switch to round 0 (eligible).
        session.rooms.status.room = Some(anim_room_view(0, 1, project));
        assert!(session.animation_guide_eligible());
        assert!(!session.animation_guide_is_final_round());
        assert!(!session.animation_guide_editing());
        assert!(!session.animation_guide_has_content());

        // Paint one art stroke so art has its own undo stack entry.
        session.execute("paint.stroke", json!({"points": [[20, 20], [60, 20]], "size": 8, "color": [1.0, 0.0, 0.0, 1.0]})).unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();
        let art_doc_before = session.active().unwrap().doc.clone();
        let art_local_rev_before = session.local_projects.status(art_doc_before.id).local_revision;
        let art_journal_len = session.journal.len();
        assert!(session.is_enabled("edit.undo"));

        // Toggle guide mode on.
        assert_eq!(session.execute("komaphone.animation.setGuideMode", json!({})).unwrap()["editing"], true);
        assert!(session.animation_guide_editing());
        assert!(session.animation_guide_visible());
        assert!(!session.is_enabled("edit.undo"), "guide history starts empty");

        // Structural/export/layer commands are blocked while editing guide.
        for blocked in [
            ("layer.new.layer", json!({})),
            ("layer.flattenImage", json!({})),
            ("file.new", json!({"width": 64, "height": 64})),
            ("edit.copyMerged", json!({})),
            ("edit.paste", json!({})),
            ("komaphone.animation.copyPrevious", json!({})),
            ("komaphone.corpse.setSegmentHeight", json!({"height": 512})),
        ] {
            let err = session.execute(blocked.0, blocked.1).unwrap_err().to_string();
            assert!(err.contains(BLOCKED_MSG), "{} returned unexpected error: {err}", blocked.0);
        }

        // Paint on guide via normal paint.stroke and via begin_guide_live_stroke.
        session.execute("paint.stroke", json!({"points": [[100, 100], [180, 100]], "size": 12, "color": [0.0, 0.8, 1.0, 0.8]})).unwrap();
        assert!(session.animation_guide_has_content());
        assert!(session.is_enabled("edit.undo"));
        assert!(Arc::ptr_eq(&session.active().unwrap().doc, &art_doc_before), "art doc untouched");
        assert_eq!(session.local_projects.status(art_doc_before.id).local_revision, art_local_rev_before);
        assert_eq!(session.local_replay.pending_len(), 0, "guide stroke never recorded in local_replay");
        assert_eq!(session.journal.len(), art_journal_len, "guide stroke never recorded in journal");

        let live_params = json!({"points": [[200, 200], [240, 200]], "size": 10, "color": [0.0, 0.8, 1.0, 0.9]});
        let live = session.begin_guide_live_stroke("paint.stroke", &live_params).unwrap();
        let seed = live.seed;
        session.offer_live_stroke(live).unwrap();
        let committed =
            session.execute("paint.stroke", json!({"points": [[200, 200], [240, 200]], "size": 10, "color": [0.0, 0.8, 1.0, 0.9], "seed": seed})).unwrap();
        assert_eq!(committed["fromLive"], true);
        assert!(Arc::ptr_eq(&session.active().unwrap().doc, &art_doc_before));

        // Undo/redo are strictly isolated from art.
        assert!(session.undo());
        assert!(session.animation_guide_has_content());
        assert!(session.execute("edit.undo", json!({})).is_ok());
        assert!(!session.animation_guide_has_content());
        assert!(!session.is_enabled("edit.undo"));
        assert!(!session.undo());
        assert!(Arc::ptr_eq(&session.active().unwrap().doc, &art_doc_before), "art stroke was NOT undone");
        assert!(session.redo());
        assert!(session.animation_guide_has_content());

        // setGuideVisible(false) exits editing.
        assert_eq!(session.execute("komaphone.animation.setGuideVisible", json!({"visible": false})).unwrap()["editing"], false);
        assert!(!session.animation_guide_editing());
        assert!(!session.animation_guide_visible());

        // clearGuide works even when not editing, and is undoable upon re-entering guide mode.
        assert_eq!(session.execute("komaphone.animation.clearGuide", json!({})).unwrap()["cleared"], true);
        assert!(!session.animation_guide_has_content());
        session.execute("komaphone.animation.setGuideMode", json!({"enabled": true})).unwrap();
        assert!(session.undo());
        assert!(session.animation_guide_has_content());

        // Flush guide to drafts.sqlite3 via flush_local_projects and verify drafts::prepare + canonical PNG + validate_originals.
        let (gw, gh, expected_rgba) = session.animation_guide_rgba8().unwrap();
        assert_eq!((gw, gh), (ANIMATION_WIDTH, ANIMATION_HEIGHT));
        session.exit_and_flush_animation_guide_for(project, true).unwrap();
        assert!(!session.animation_guide_editing());
        session.flush_local_projects(Duration::from_secs(10)).unwrap();

        let mut store = photocraft_local_store::Store::open(&db_path, Default::default()).unwrap();
        let req = PrepareRequest {
            assignment: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 },
            author: person(0).id,
            project,
            revision: art_local_rev_before,
            mode: Mode::Animation { rotations: 1 },
            note: String::new(),
            freeze: false,
            allow_guide: true,
            inherited_background: None,
        };
        let prepared = prepare(&store, &req).unwrap();
        let guide_ref = prepared.submission.guide.expect("non-blank guide must be attached");
        assert!(!prepared.submission.assets.contains(&guide_ref), "guide must stay outside Submission.assets");
        let guide_bytes =
            prepared.assets.iter().find(|b| format!("{:x}", Sha256::digest(b)) == guide_ref.hash.as_str()).expect("guide bytes must be queued for upload");
        assert_eq!(guide_bytes.as_slice(), encode_canonical_guide_png(&expected_rgba).unwrap().as_slice());

        // Final-round and Corpse omit guide even when a guide row exists.
        let mut final_req = PrepareRequest { allow_guide: false, ..req };
        assert!(prepare(&store, &final_req).unwrap().submission.guide.is_none());
        final_req.allow_guide = true;
        final_req.mode = Mode::ExquisiteCorpse;
        assert!(prepare(&store, &final_req).is_err(), "1536x1024 fails corpse extent check");

        // Verify validate_originals succeeds and RevealedEntry::Artwork does not contain guide.
        let mut room = Room::new(RoomId::new(&"1".repeat(32)).unwrap(), person(0), Mode::Animation { rotations: 1 }, None).unwrap();
        room.apply(person(1).id, room.revision(), 0, Action::Join { participant: person(1) }).unwrap();
        room.apply(person(0).id, room.revision(), 0, Action::Ready { ready: true }).unwrap();
        room.apply(person(1).id, room.revision(), 0, Action::Ready { ready: true }).unwrap();
        let projects =
            vec![project, ProjectId::new(&"4".repeat(32)).unwrap(), ProjectId::new(&"5".repeat(32)).unwrap(), ProjectId::new(&"6".repeat(32)).unwrap()];
        room.apply(person(0).id, room.revision(), 0, Action::Start { game: GameId::new(&"2".repeat(32)).unwrap(), projects }).unwrap();
        room.apply(person(0).id, room.revision(), 1, Action::Submit { epoch: room.epoch(), submission: prepared.submission.clone() }).unwrap();
        room.apply(person(0).id, room.revision(), 2, Action::End { reason: "done".into() }).unwrap();
        let reveal_view = room.view(person(0).id).unwrap();
        let manifest =
            GalleryManifest::from_reveal(ProjectId::new(&"2".repeat(32)).unwrap(), &reveal_view, person(0).id, "2026-12-18T00:00:00Z".into()).unwrap();
        let required = manifest.required_assets().unwrap();
        assert!(!required.contains(&guide_ref));
        let mut all_objs: BTreeMap<AssetHash, Vec<u8>> = BTreeMap::new();
        for b in prepared.assets {
            all_objs.insert(AssetHash::new(&format!("{:x}", Sha256::digest(&b))).unwrap(), b);
        }
        let obj_map: BTreeMap<AssetHash, Vec<u8>> = required.into_iter().map(|a| (a.hash, all_objs.get(&a.hash).unwrap().clone())).collect();
        let bundle = GalleryBundle { manifest, objects: obj_map };
        crate::gallery_media::validate_originals(&bundle).unwrap();

        // Persistence across reopen.
        drop(store);
        drop(session);
        let mut reopened = Session::new();
        reopened.enable_local_projects(db_path.clone(), Default::default()).unwrap();
        reopened.flush_local_projects(Duration::from_secs(20)).unwrap();
        reopened.rooms.status.profile = Some(person(0));
        reopened.rooms.status.room = Some(anim_room_view(0, 1, project));
        reopened.open_room_draft().unwrap();
        reopened.flush_local_projects(Duration::from_secs(20)).unwrap();
        assert!(reopened.animation_guide_has_content());
        assert_eq!(reopened.animation_guide_rgba8().unwrap().2, expected_rgba);

        // Blank (cleared) guide omits Submission.guide on prepare.
        store = photocraft_local_store::Store::open(&db_path, Default::default()).unwrap();
        store.save_guide(project, &[]).unwrap();
        let blank_req = PrepareRequest {
            assignment: AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 },
            author: person(0).id,
            project,
            revision: art_local_rev_before,
            mode: Mode::Animation { rotations: 1 },
            note: String::new(),
            freeze: false,
            allow_guide: true,
            inherited_background: None,
        };
        assert!(prepare(&store, &blank_req).unwrap().submission.guide.is_none());

        // Blank Corpse doc with allow_guide: false/true never emits guide.
        let corpse_proj = ProjectId::new(&"9".repeat(32)).unwrap();
        crate::rooms::drafts::open(&mut store, corpse_proj, Mode::ExquisiteCorpse).unwrap();
        store.save_guide(corpse_proj, &encode_canonical_guide_png(&expected_rgba).unwrap()).unwrap();
        let corpse_req = PrepareRequest {
            assignment: AssignmentId { game: GameId::new(&"8".repeat(32)).unwrap(), chain: 0, round: 0 },
            author: person(0).id,
            project: corpse_proj,
            revision: 1,
            mode: Mode::ExquisiteCorpse,
            note: String::new(),
            freeze: false,
            allow_guide: true,
            inherited_background: None,
        };
        assert!(prepare(&store, &corpse_req).unwrap().submission.guide.is_none());
    }

    #[test]
    fn animation_guide_failed_save_skips_auto_retry_preserves_row_and_gates_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("drafts.sqlite3");
        let project = ProjectId::new(&"7".repeat(32)).unwrap();
        let assignment = AssignmentId { game: GameId::new(&"2".repeat(32)).unwrap(), chain: 0, round: 0 };

        let mut session = Session::new();
        session.enable_local_projects(db_path.clone(), Default::default()).unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();
        session.rooms.status.profile = Some(person(0));
        session.rooms.status.room = Some(anim_room_view(0, 1, project));
        session.open_room_draft().unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();
        let art_rev = session.local_projects.status(session.active().unwrap().doc.id).local_revision;

        // Paint on guide and confirm flush_local_projects waits for the dirty guide save to commit.
        session.execute("komaphone.animation.setGuideMode", json!({"enabled": true})).unwrap();
        session.execute("paint.stroke", json!({"points": [[40, 40], [100, 40]], "size": 10, "color": [0.1, 0.7, 1.0, 1.0]})).unwrap();
        session.flush_local_projects(Duration::from_secs(10)).unwrap();
        let store = photocraft_local_store::Store::open(&db_path, Default::default()).unwrap();
        let initial_saved = store.load_guide(project).unwrap().expect("flush_local_projects must commit dirty guide");
        let attempts_after_first = session.animation_guide.as_ref().unwrap().encode_attempts;
        assert_eq!(attempts_after_first, 1);

        // Force encode_guide_state to fail (size mismatch simulating encode error); ensure saved row is kept
        // and subsequent poll_local_projects frames do NOT re-encode synchronously.
        {
            let guide = session.animation_guide.as_mut().unwrap();
            Arc::make_mut(&mut guide.doc.doc).size = Size { width: 8, height: 8 };
            guide.doc.revision += 1;
            guide.cached_revision = None;
            guide.cached_rgba8 = None;
        }
        let failed_rev = session.animation_guide.as_ref().unwrap().doc.revision;
        for _ in 0..5 {
            session.poll_local_projects();
        }
        assert_eq!(session.animation_guide.as_ref().unwrap().encode_attempts, attempts_after_first + 1);
        assert_eq!(session.animation_guide.as_ref().unwrap().failed_save_revision, Some(failed_rev));
        assert!(session.local_projects.notice.as_deref().is_some_and(|n| n.contains("Animation guide save failed")));
        let start = Instant::now();
        assert!(session.flush_local_projects(Duration::from_secs(5)).is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "flush_local_projects must return guide error without spinning");
        assert_eq!(store.load_guide(project).unwrap().as_deref(), Some(initial_saved.as_slice()), "encode error must not erase saved guide");

        // Restoring valid size alone still does not auto-retry the failed revision until explicit flush.
        {
            let guide = session.animation_guide.as_mut().unwrap();
            Arc::make_mut(&mut guide.doc.doc).size = Size { width: ANIMATION_WIDTH, height: ANIMATION_HEIGHT };
            guide.cached_rgba8 = None;
        }
        session.poll_local_projects();
        assert_eq!(session.animation_guide.as_ref().unwrap().encode_attempts, attempts_after_first + 1);
        session.flush_animation_guide().unwrap();
        session.flush_local_projects(Duration::from_secs(10)).unwrap();
        assert_eq!(session.animation_guide.as_ref().unwrap().encode_attempts, attempts_after_first + 2);
        assert_eq!(session.animation_guide.as_ref().unwrap().failed_save_revision, None);

        // A new edit clears failed_save_revision and saves automatically.
        {
            let guide = session.animation_guide.as_mut().unwrap();
            Arc::make_mut(&mut guide.doc.doc).size = Size { width: 8, height: 8 };
            guide.doc.revision += 1;
            guide.cached_revision = None;
            guide.cached_rgba8 = None;
        }
        session.poll_local_projects();
        assert!(session.animation_guide.as_ref().unwrap().failed_save_revision.is_some());
        {
            let guide = session.animation_guide.as_mut().unwrap();
            Arc::make_mut(&mut guide.doc.doc).size = Size { width: ANIMATION_WIDTH, height: ANIMATION_HEIGHT };
            guide.cached_rgba8 = None;
        }
        session.execute("paint.stroke", json!({"points": [[120, 40], [160, 40]], "size": 10, "color": [0.2, 0.9, 0.4, 1.0]})).unwrap();
        session.flush_local_projects(Duration::from_secs(10)).unwrap();
        assert_eq!(session.animation_guide.as_ref().unwrap().failed_save_revision, None);

        // Worker-side SaveGuide failure marks failed_save_revision (no tight retry loop) and gates PrepareRoom(allow_guide: true).
        let worker_fail_rev = session.animation_guide.as_ref().unwrap().doc.revision + 1;
        let attempts_before_worker_fail = session.animation_guide.as_ref().unwrap().encode_attempts;
        {
            let guide = session.animation_guide.as_mut().unwrap();
            guide.doc.revision = worker_fail_rev;
            guide.pending_save_revision = Some(worker_fail_rev);
        }
        assert!(session.try_save_local_guide(project, worker_fail_rev, vec![0u8; photocraft_party::MAX_GUIDE_BYTES as usize + 1]).unwrap());
        assert!(session.flush_local_projects(Duration::from_secs(10)).is_err());
        assert_eq!(session.animation_guide.as_ref().unwrap().failed_save_revision, Some(worker_fail_rev));
        for _ in 0..5 {
            session.poll_local_projects();
        }
        assert_eq!(session.animation_guide.as_ref().unwrap().encode_attempts, attempts_before_worker_fail);

        // PrepareRoom with allow_guide: true is blocked on the worker until a SaveGuide succeeds.
        session.exit_animation_guide_editing();
        session
            .prepare_assigned_submission(PrepareRequest {
                assignment,
                author: person(0).id,
                project,
                revision: art_rev,
                mode: Mode::Animation { rotations: 1 },
                note: String::new(),
                freeze: false,
                allow_guide: true,
                inherited_background: None,
            })
            .unwrap();
        wait_prepare_done(&mut session);
        assert!(
            session.rooms.submission_error().is_some_and(|e| e.contains("Animation guide could not be saved locally")),
            "expected gated guide error, got {:?}",
            session.rooms.submission_error()
        );

        // allow_guide: false is unaffected by failed_guide_saves (fails only at room-client unconfigured step, not guide gate).
        session
            .prepare_assigned_submission(PrepareRequest {
                assignment,
                author: person(0).id,
                project,
                revision: art_rev,
                mode: Mode::Animation { rotations: 1 },
                note: String::new(),
                freeze: false,
                allow_guide: false,
                inherited_background: None,
            })
            .unwrap();
        wait_prepare_done(&mut session);
        assert!(session.rooms.submission_error().is_none_or(|e| !e.contains("Animation guide could not be saved locally")));

        // Explicit retry saves the guide and clears the worker gate so PrepareRoom(allow_guide: true) passes preparation.
        session.flush_animation_guide().unwrap();
        session.flush_local_projects(Duration::from_secs(10)).unwrap();
        session
            .prepare_assigned_submission(PrepareRequest {
                assignment,
                author: person(0).id,
                project,
                revision: art_rev,
                mode: Mode::Animation { rotations: 1 },
                note: String::new(),
                freeze: false,
                allow_guide: true,
                inherited_background: None,
            })
            .unwrap();
        wait_prepare_done(&mut session);
        assert!(session.rooms.submission_error().is_none_or(|e| !e.contains("Animation guide could not be saved locally")));

        // Global local_projects.error suppresses best-effort auto-flush.
        let attempts_before_global_err = session.animation_guide.as_ref().unwrap().encode_attempts;
        session.animation_guide.as_mut().unwrap().doc.revision += 1;
        session.local_projects.error = Some("disk offline".into());
        session.poll_local_projects();
        assert_eq!(session.animation_guide.as_ref().unwrap().encode_attempts, attempts_before_global_err);
    }

    #[test]
    fn animation_guide_edge_cases_transfer_visibility_stale_attach_and_off_canvas_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("drafts.sqlite3");
        let project = ProjectId::new(&"5".repeat(32)).unwrap();

        let mut session = Session::new();
        session.enable_local_projects(db_path.clone(), Default::default()).unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();
        session.rooms.status.profile = Some(person(0));
        session.rooms.status.room = Some(anim_room_view(0, 1, project));
        session.open_room_draft().unwrap();
        session.flush_local_projects(Duration::from_secs(20)).unwrap();

        session.execute("komaphone.animation.setGuideMode", json!({"enabled": true})).unwrap();
        assert_eq!(classify_command("edit.transform.again", true), GuideRoute::Block);
        assert_eq!(classify_command("brush.defineFromSelection", true), GuideRoute::Block);

        // Non-document-mutating tools.* and swatches.* commands pass through while editing a guide.
        let art_doc_ptr = session.active().unwrap().doc.clone();
        let replay_before = session.local_replay.pending_len();
        session.execute("tools.setColors", json!({"foreground": "#112233", "background": "#ddeeff"})).unwrap();
        let fg_set = session.tools.foreground;
        let bg_set = session.tools.background;
        assert_ne!(fg_set, bg_set);
        session.execute("tools.swapColors", json!({})).unwrap();
        assert_eq!(session.tools.foreground, bg_set);
        assert_eq!(session.tools.background, fg_set);
        session.execute("tools.defaultColors", json!({})).unwrap();
        assert_eq!(session.tools.foreground, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(session.tools.background, [1.0, 1.0, 1.0, 1.0]);
        session.execute("tools.setBrush", json!({"brush": {"size": 20}})).unwrap();
        let size_before = session.tools.brush.size;
        session.execute("tools.increaseBrushSize", json!({})).unwrap();
        assert!(session.tools.brush.size > size_before);
        session.execute("swatches.add", json!({"name": "GuideBlue", "color": "#2266cc"})).unwrap();
        session.execute("swatches.use", json!({"swatch": "GuideBlue"})).unwrap();
        assert_ne!(session.tools.foreground, [0.0, 0.0, 0.0, 1.0]);
        assert!(Arc::ptr_eq(&session.active().unwrap().doc, &art_doc_ptr));
        assert_eq!(session.local_replay.pending_len(), replay_before);

        // Strictly off-canvas pixels must not mark the guide as having content.
        {
            let guide = session.animation_guide.as_mut().unwrap();
            let layer = Arc::make_mut(&mut guide.doc.doc).layers.first_mut().unwrap();
            let surface = crate::pixels_mut(layer).unwrap();
            surface.try_write_region(photocraft_geom::Rect::new(-10, -10, -9, -9), &[1.0, 0.0, 0.0, 1.0]).unwrap();
            assert!(!surface.content_bounds().is_empty());
            guide.doc.revision += 1;
            guide.refresh_content_flag();
        }
        assert!(!session.animation_guide_has_content());
        assert!(session.animation_guide_rgba8().is_none());

        // On-canvas stroke; hiding guide exits editing AND queues a flush.
        session.execute("paint.stroke", json!({"points": [[50, 50], [120, 50]], "size": 10, "color": [0.0, 0.5, 1.0, 1.0]})).unwrap();
        assert!(session.animation_guide_has_content());
        session.execute("komaphone.animation.setGuideVisible", json!({"visible": false})).unwrap();
        assert!(!session.animation_guide_editing());
        assert!(session.animation_guide.as_ref().unwrap().pending_save_revision.is_some());
        session.flush_local_projects(Duration::from_secs(10)).unwrap();
        let store = photocraft_local_store::Store::open(&db_path, Default::default()).unwrap();
        let first_png = store.load_guide(project).unwrap().expect("hiding guide while editing must flush");

        // Dirty in-memory guide must not be overwritten by a late attach_loaded_animation_guide for the same project.
        session.execute("komaphone.animation.setGuideMode", json!({"enabled": true})).unwrap();
        session.execute("paint.stroke", json!({"points": [[300, 300], [360, 300]], "size": 10, "color": [1.0, 0.2, 0.2, 1.0]})).unwrap();
        let updated_rgba = session.animation_guide_rgba8().unwrap().2;
        session.attach_loaded_animation_guide(project, Some(first_png));
        assert_eq!(session.animation_guide_rgba8().unwrap().2, updated_rgba);

        // During Phase::Transfer, hiding and re-showing the active guide both stay enabled.
        let mut transfer_view = anim_room_view(0, 1, project);
        transfer_view.phase = Phase::Transfer;
        session.rooms.status.room = Some(transfer_view);
        session.sync_animation_guide_after_room_change();
        assert!(!session.animation_guide_editing());
        assert!(session.is_enabled("komaphone.animation.setGuideVisible"));
        session.execute("komaphone.animation.setGuideVisible", json!({"visible": false})).unwrap();
        assert!(!session.animation_guide_visible());
        assert!(session.is_enabled("komaphone.animation.setGuideVisible"));
        session.execute("komaphone.animation.setGuideVisible", json!({"visible": true})).unwrap();
        assert!(session.animation_guide_visible());

        // Switching to a non-matching document must keep animation_guide_editing false even if the flag is set,
        // and setGuideVisible(true) must not mutate the non-matching guide.
        session.animation_guide.as_mut().unwrap().visible = false;
        session.execute("file.new", json!({"width": 64, "height": 64})).unwrap();
        session.animation_guide.as_mut().unwrap().editing = true;
        assert!(!session.animation_guide_editing());
        assert!(session.set_animation_guide_visible(true).is_err());
        assert!(!session.animation_guide.as_ref().unwrap().visible);

        // Even while the active doc is eligible, a guide belonging to a different project is not considered editing.
        session.set_active(0);
        session.rooms.status.room = Some(anim_room_view(0, 1, project));
        assert!(session.animation_guide_eligible());
        session.animation_guide.as_mut().unwrap().project = ProjectId::new(&"f".repeat(32)).unwrap();
        session.animation_guide.as_mut().unwrap().editing = true;
        assert!(!session.animation_guide_editing());
    }
}
