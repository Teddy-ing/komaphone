//! Assigned drafts and exact durable submission packages, prepared on the local I/O worker.
use crate::{EngineError, Result, Session};
use image::{ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits};
use photocraft_doc::{Color, ColorMode, Document, Layer, LayerContent, SampleType, Size};
use photocraft_local_store::{LoadedDraft, ReplayKind, ReplayRecord, RevisionSummary, SaveRequest, Store};
use photocraft_party::replay_artifact::{ReplayArtifact, ReplayArtifactStep};
use photocraft_party::room::Phase;
use photocraft_party::{
    ANIMATION_HEIGHT, ANIMATION_WIDTH, AssetHash, AssetRef, AssignmentId, CheckpointId, CheckpointRef, EventId, MAX_ANIMATION_LAYER_BYTES, Mode, ParticipantId,
    ProjectId, ReplayId, ReplayRef, Submission, SubmissionId,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;

const BACKGROUND_XMP_NS: &str = "urn:komaphone:background:1";
const BACKGROUND_XMP_ATTR: &str = "komaphone:source=\"";
const MAX_LAYER_DECODE_ALLOC_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) struct PrepareRequest {
    pub assignment: AssignmentId,
    pub author: ParticipantId,
    pub project: ProjectId,
    pub revision: u64,
    pub mode: Mode,
    pub note: String,
    pub freeze: bool,
    pub allow_guide: bool,
    pub inherited_background: Option<AssetRef>,
}
pub(crate) const MAX_PARTY_REPLAY_STEPS: usize = 36;
pub(crate) const MAX_PARTY_REPLAY_PACK_BYTES: u64 = 4 * 1024 * 1024;
const _: () = assert!(MAX_PARTY_REPLAY_PACK_BYTES <= photocraft_party::MAX_ASSET_BYTES);
const MAX_SUBMISSION_OPERATIONS: usize = 8190;
const MAX_OUTBOX_PENDING_BYTES: u64 = 384 * 1024 * 1024;
const RPC_UPLOAD_HEADER_OVERHEAD: u64 = 320;
const RPC_APPLY_ENVELOPE_OVERHEAD: usize = 512;

pub(crate) struct Prepared {
    pub submission: Submission,
    pub assets: Vec<Vec<u8>>,
    pub local_revision: u64,
    pub freeze: bool,
}

impl Session {
    pub(crate) fn freeze_room_deadline(&mut self) {
        let Some(room) = self.rooms.status.room.as_ref() else { return };
        if room.phase != Phase::Transfer || self.rooms.busy() || self.local_projects.preparing_room {
            return;
        }
        let Some(assignment) = room.assignment.as_ref().filter(|a| !a.submitted) else { return };
        if self.local_projects.frozen_assignment == Some(assignment.assignment.id) {
            return;
        }
        let Some(author) = self.rooms.status.profile.as_ref().map(|p| p.id) else { return };
        let project = assignment.assignment.project;
        let id = assignment.assignment.id;
        let epoch = room.epoch;
        let room_id = room.id;
        let mode = room.mode;
        let allow_guide = matches!(mode, Mode::Animation { .. }) && mode.rounds(room.members.len()).is_ok_and(|rounds| id.round.saturating_add(1) < rounds);
        let inherited_background = if matches!(mode, Mode::Animation { .. }) { assignment.background } else { None };
        let pin = self
            .rooms
            .status
            .freeze_pin
            .as_ref()
            .filter(|pin| pin.room == room_id && pin.epoch == epoch && pin.assignment == id && pin.project == project)
            .cloned();
        if let Some(pin) = pin {
            let note = self.rooms.status.note_draft.as_ref().filter(|draft| draft.assignment == id).map(|draft| draft.note.clone()).unwrap_or_default();
            if allow_guide {
                if let Err(error) = self.exit_and_flush_animation_guide_for(project, false) {
                    self.rooms.set_submission_error(error.to_string());
                    return;
                }
            } else {
                self.exit_animation_guide_editing();
            }
            let request =
                PrepareRequest { assignment: id, author, project, revision: pin.revision, mode, note, freeze: true, allow_guide, inherited_background };
            if let Err(error) = self.prepare_assigned_submission(request) {
                self.rooms.set_submission_error(error.to_string());
                return;
            }
            self.local_projects.frozen_assignment = Some(id);
            return;
        }
        let revision = self
            .documents()
            .iter()
            .map(|d| self.local_projects.status(d.doc.id))
            .find(|s| s.project == Some(project))
            .map(|s| s.local_revision)
            .or_else(|| self.local_projects.drafts.iter().find(|d| d.project == project).map(|d| d.revision));
        let Some(revision) = revision.filter(|r| *r > 0) else { return };
        let pin = crate::rooms::FreezePin { room: room_id, epoch, assignment: id, project, revision };
        if let Err(error) = self.pin_room_freeze(pin) {
            self.rooms.set_submission_error(error.to_string());
        }
    }
    pub fn open_room_draft(&mut self) -> Result<()> {
        let room = self.rooms.status.room.as_ref().ok_or_else(|| EngineError::Other("Join a room first".into()))?;
        if room.phase != Phase::Drawing {
            return Err(EngineError::Other("The room is not accepting drawing edits".into()));
        }
        let assignment = room.assignment.as_ref().filter(|a| !a.submitted).ok_or_else(|| EngineError::Other("No editable assignment".into()))?;
        let project = assignment.assignment.project;
        let mode = room.mode;
        let required_background = if matches!(mode, Mode::Animation { .. }) { assignment.background } else { None };
        let background_png: Option<(AssetRef, Arc<Vec<u8>>)> = match required_background {
            Some(asset) => match self.rooms.media.png(asset.hash) {
                Some(png) => Some((asset, png)),
                None if self.local_project_exists(project) => None,
                None => return Err(EngineError::Other("Loading the inherited background; retry when ready".into())),
            },
            None => None,
        };
        self.open_assigned_local_project(project, mode, required_background, background_png)
    }
    pub fn submit_room_draft(&mut self, note: String) -> Result<()> {
        photocraft_party::validate_label(&note, photocraft_party::MAX_NOTE_BYTES, true).map_err(|e| EngineError::Other(e.to_string()))?;
        let room = self.rooms.status.room.as_ref().ok_or_else(|| EngineError::Other("Join a room first".into()))?;
        if !matches!(room.phase, Phase::Drawing | Phase::Transfer) {
            return Err(EngineError::Other("Submissions are not open".into()));
        }
        let assignment = room.assignment.as_ref().filter(|a| !a.submitted).ok_or_else(|| EngineError::Other("No pending assignment".into()))?;
        let author = self.rooms.status.profile.as_ref().ok_or_else(|| EngineError::Other("Connect your profile first".into()))?.id;
        if room.phase == Phase::Transfer {
            if self.rooms.busy() || self.local_projects.preparing_room {
                return Err(EngineError::Other("Submission work is already pending".into()));
            }
            // A retry always uses the first committed deadline pin and deterministic IDs.
            self.local_projects.frozen_assignment = None;
            self.clear_animation_guide_save_failure();
            self.freeze_room_deadline();
            return if self.rooms.busy() || self.local_projects.preparing_room {
                Ok(())
            } else {
                Err(EngineError::Other("No saved assigned revision is available to freeze; preserve the local draft".into()))
            };
        }
        let assignment_id = assignment.assignment.id;
        let project = assignment.assignment.project;
        let mode = room.mode;
        let freeze = room.phase == Phase::Transfer;
        let allow_guide =
            matches!(mode, Mode::Animation { .. }) && mode.rounds(room.members.len()).is_ok_and(|rounds| assignment_id.round.saturating_add(1) < rounds);
        let inherited_background = if matches!(mode, Mode::Animation { .. }) { assignment.background } else { None };
        let document = self.active().ok_or_else(|| EngineError::Other("Open your assigned drawing".into()))?;
        let local = self.local_projects.status(document.doc.id);
        if local.project != Some(project) || !self.local_document_saved(document.doc.id) {
            return Err(EngineError::Other("Open the assigned drawing and wait for Saved locally before submitting".into()));
        }
        if allow_guide {
            self.exit_and_flush_animation_guide_for(project, true)?;
        } else {
            self.exit_animation_guide_editing();
        }
        self.prepare_assigned_submission(PrepareRequest {
            assignment: assignment_id,
            author,
            project,
            revision: local.local_revision,
            mode,
            note,
            freeze,
            allow_guide,
            inherited_background,
        })
    }
}

fn dimensions(mode: Mode) -> (u32, u32) {
    match mode {
        Mode::Animation { .. } => (1536, 1024),
        Mode::ExquisiteCorpse => (1024, 512),
    }
}
#[cfg(test)]
pub(crate) fn open(store: &mut Store, project: ProjectId, mode: Mode) -> std::result::Result<LoadedDraft, String> {
    open_with_background(store, project, mode, None, None)
}
pub(crate) fn open_with_background(
    store: &mut Store,
    project: ProjectId,
    mode: Mode,
    required_background: Option<AssetRef>,
    background_png: Option<(AssetRef, &[u8])>,
) -> std::result::Result<LoadedDraft, String> {
    match store.load(project) {
        Ok(loaded) => return Ok(loaded),
        Err(photocraft_local_store::Error::NotFound) => {}
        Err(error) => return Err(error.to_string()),
    }
    let (width, height) = dimensions(mode);
    let mut document = Document::with_background("Room drawing", Size { width, height }, ColorMode::Rgb, SampleType::U8, Color::WHITE);
    let mut inherited_hash: Option<AssetHash> = None;
    if matches!(mode, Mode::Animation { .. }) {
        if let Some((bg_ref, png_bytes)) = background_png {
            if required_background.is_some_and(|expected| expected != bg_ref) {
                return Err("Inherited background reference changed; retry opening the round".into());
            }
            let rgba = decode_animation_background_rgba8(bg_ref, png_bytes)?;
            let fmt = document.pixel_format();
            let mut surface = photocraft_raster::Surface::new(fmt);
            write_rgba8_to_surface(&mut surface, width, height, &rgba)?;
            if let Some(bg_layer) = document.layers.first_mut() {
                bg_layer.content = LayerContent::Raster(surface);
                bg_layer.xmp = Some(background_xmp(&bg_ref.hash).into());
            }
            document.icc_profile = Some(photocraft_cms::Builtin::Srgb.profile().to_bytes());
            inherited_hash = Some(bg_ref.hash);
        } else if required_background.is_some() {
            return Err("Loading the inherited background; retry when ready".into());
        }
        // Start every Animation round with a fresh blank transparent foreground layer active
        // above the pinned Background so players do not accidentally paint subjects onto it.
        document.layers.push(Layer::raster("Layer 1", document.pixel_format()));
    }
    let (command, params) = match inherited_hash {
        Some(asset_hash) => {
            ("komaphone.animation.baseline".into(), json!({"width": width, "height": height, "background": "inherited", "asset": asset_hash.as_str()}))
        }
        None => ("file.new".into(), json!({"width": width, "height": height, "background": "white"})),
    };
    let request = SaveRequest {
        project,
        expected_revision: 0,
        request_id: photocraft_local_store::fresh_event_id().map_err(|e| e.to_string())?,
        title: "Room drawing".into(),
        document,
        event: ReplayRecord { schema_version: 1, command, params, elapsed_ms: 0, kind: ReplayKind::Baseline },
    };
    store.save(&request).map_err(|e| e.to_string())?;
    store.load(project).map_err(|e| e.to_string())
}
fn background_xmp(source: &AssetHash) -> String {
    format!(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description xmlns:komaphone=\"{BACKGROUND_XMP_NS}\" {BACKGROUND_XMP_ATTR}{}\"/></rdf:RDF></x:xmpmeta>",
        source.as_str()
    )
}
fn parse_background_source_hash(xmp: Option<&str>) -> Option<AssetHash> {
    let text = xmp?;
    if !text.contains(BACKGROUND_XMP_NS) {
        return None;
    }
    let rest = text.split_once(BACKGROUND_XMP_ATTR)?.1;
    let raw = rest.as_bytes();
    if raw.get(64) != Some(&b'"') {
        return None;
    }
    let hex = std::str::from_utf8(raw.get(..64)?).ok()?;
    AssetHash::new(hex).ok()
}
fn decode_animation_background_rgba8(asset: AssetRef, png_bytes: &[u8]) -> std::result::Result<Vec<u8>, String> {
    asset.validate().map_err(|e| e.to_string())?;
    if asset.bytes > MAX_ANIMATION_LAYER_BYTES || png_bytes.len() as u64 != asset.bytes {
        return Err("Inherited background size does not match the authorized asset".into());
    }
    if hash(png_bytes) != asset.hash.as_str() {
        return Err("Inherited background checksum does not match the authorized asset".into());
    }
    let mut reader = ImageReader::with_format(std::io::Cursor::new(png_bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(ANIMATION_WIDTH);
    limits.max_image_height = Some(ANIMATION_HEIGHT);
    limits.max_alloc = Some(MAX_LAYER_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|e| format!("Cannot read inherited background PNG: {e}"))?;
    if decoder.dimensions() != (ANIMATION_WIDTH, ANIMATION_HEIGHT) || decoder.color_type() != ColorType::Rgba8 {
        return Err("Inherited background must be a canonical 1536 × 1024 RGBA8 PNG".into());
    }
    Ok(DynamicImage::from_decoder(decoder).map_err(|e| format!("Cannot decode inherited background PNG: {e}"))?.into_rgba8().into_raw())
}
fn write_rgba8_to_surface(surface: &mut photocraft_raster::Surface, width: u32, height: u32, rgba: &[u8]) -> std::result::Result<(), String> {
    let row_bytes = usize::try_from(width).ok().and_then(|w| w.checked_mul(4)).ok_or("Canvas width overflow")?;
    let expected = row_bytes.checked_mul(usize::try_from(height).map_err(|_| "Canvas height overflow")?).ok_or("Canvas pixel overflow")?;
    if rgba.len() != expected {
        return Err("RGBA8 buffer length mismatch".into());
    }
    let strip_rows = 64usize;
    let strip_bytes = row_bytes.checked_mul(strip_rows).ok_or("Canvas strip overflow")?;
    let mut samples = Vec::with_capacity(strip_bytes);
    let width_i32 = i32::try_from(width).map_err(|_| "Canvas width overflow")?;
    for (strip_index, pixels) in rgba.chunks(strip_bytes).enumerate() {
        if pixels.iter().all(|&sample| sample == 0) {
            continue;
        }
        let rows = pixels.len() / row_bytes;
        let y0 = i32::try_from(strip_index.saturating_mul(strip_rows)).map_err(|_| "Canvas height overflow")?;
        let y1 = y0.checked_add(i32::try_from(rows).map_err(|_| "Canvas height overflow")?).ok_or("Canvas height overflow")?;
        samples.clear();
        samples.extend(pixels.iter().map(|&sample| f32::from(sample) / 255.0));
        surface.try_write_region(photocraft_geom::Rect::new(0, y0, width_i32, y1), &samples).map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn animation_background_unchanged(baseline: &Document, current: &Document) -> bool {
    let (Some(b), Some(c)) = (baseline.background(), current.background()) else {
        return false;
    };
    baseline.size == current.size
        && baseline.mode == current.mode
        && baseline.depth == current.depth
        && baseline.icc_profile == current.icc_profile
        && b.blend == c.blend
        && b.opacity == c.opacity
        && b.fill_opacity == c.fill_opacity
        && b.clipped == c.clipped
        && b.mask == c.mask
        && b.vector_mask == c.vector_mask
        && b.effects == c.effects
        && b.excluded_channels == c.excluded_channels
        && b.blend_if == c.blend_if
        && b.advanced == c.advanced
        && b.content == c.content
}
fn rgba_is_blank_background(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().all(|px| *px == [255, 255, 255, 255] || px[3] == 0)
}

type OptionalLayerAsset = (Option<AssetRef>, Option<Vec<u8>>);

fn extract_animation_background(
    final_doc: &Document,
    mode: Mode,
    inherited_background: Option<AssetRef>,
    bg_unchanged: bool,
    baseline_bg_source: Option<AssetHash>,
) -> std::result::Result<OptionalLayerAsset, String> {
    if !matches!(mode, Mode::Animation { .. }) {
        return Ok((None, None));
    }
    if let Some(inherited) = inherited_background
        && bg_unchanged
        && baseline_bg_source == Some(inherited.hash)
    {
        return Ok((Some(inherited), None));
    }
    let Some(bg_layer) = final_doc.background() else {
        return Ok((None, None));
    };
    let mut visible_bg = bg_layer.clone();
    visible_bg.visible = true;
    let mut bg_doc = final_doc.clone();
    bg_doc.layers = vec![visible_bg];
    let bg_rgba = render_doc_srgb_rgba8(&bg_doc)?;
    if rgba_is_blank_background(&bg_rgba) {
        return Ok((None, None));
    }
    let canonical = png(ANIMATION_WIDTH, ANIMATION_HEIGHT, &bg_rgba)?;
    if canonical.len() as u64 > MAX_ANIMATION_LAYER_BYTES {
        return Err("Animation background exceeds the 8 MiB limit; simplify the background and retry.".into());
    }
    let bg_ref = AssetRef { hash: AssetHash::new(&hash(&canonical)).map_err(|e| e.to_string())?, bytes: canonical.len() as u64 };
    if inherited_background == Some(bg_ref) { Ok((Some(bg_ref), None)) } else { Ok((Some(bg_ref), Some(canonical))) }
}

fn extract_animation_foreground(final_doc: &Document, mode: Mode) -> std::result::Result<OptionalLayerAsset, String> {
    if !matches!(mode, Mode::Animation { .. }) || final_doc.background().is_none() {
        return Ok((None, None));
    }
    let fg_layers = final_doc.layers.get(1..).unwrap_or_default();
    let fg_rgba = if fg_layers.iter().all(|l| !l.visible || l.opacity <= 0.0) {
        let len = usize::try_from(u64::from(ANIMATION_WIDTH) * u64::from(ANIMATION_HEIGHT) * 4).map_err(|_| "Foreground size overflow")?;
        vec![0u8; len]
    } else {
        let mut fg_doc = final_doc.clone();
        fg_doc.layers = fg_layers.to_vec();
        if let Some(first) = fg_doc.layers.first_mut() {
            first.clipped = false;
        }
        render_doc_srgb_rgba8(&fg_doc)?
    };
    let canonical = png(ANIMATION_WIDTH, ANIMATION_HEIGHT, &fg_rgba)?;
    if canonical.len() as u64 > MAX_ANIMATION_LAYER_BYTES {
        return Err("Animation foreground exceeds the 8 MiB limit; simplify the foreground and retry.".into());
    }
    let fg_ref = AssetRef { hash: AssetHash::new(&hash(&canonical)).map_err(|e| e.to_string())?, bytes: canonical.len() as u64 };
    Ok((Some(fg_ref), Some(canonical)))
}
fn render_doc_srgb_rgba8(doc: &Document) -> std::result::Result<Vec<u8>, String> {
    let mut composite = photocraft_compose::flatten(doc);
    photocraft_party::canonical_color::to_srgb(doc, &mut composite.px).map_err(|e| e.to_string())?;
    Ok(composite.to_rgba8().pixels)
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn short_hash(bytes: &[u8]) -> std::result::Result<String, String> {
    hash(bytes).get(..32).map(str::to_owned).ok_or_else(|| "Invalid artifact identity".into())
}
fn add(objects: &mut BTreeMap<AssetHash, Vec<u8>>, bytes: Vec<u8>) -> std::result::Result<AssetRef, String> {
    add_bounded(objects, bytes, true)
}
fn add_bounded(objects: &mut BTreeMap<AssetHash, Vec<u8>>, bytes: Vec<u8>, manifest_limit: bool) -> std::result::Result<AssetRef, String> {
    let asset = AssetRef { hash: AssetHash::new(&hash(&bytes)).map_err(|e| e.to_string())?, bytes: bytes.len() as u64 };
    asset.validate().map_err(|e| e.to_string())?;
    if !objects.contains_key(&asset.hash) {
        let total = objects.values().map(|b| b.len() as u64).fold(asset.bytes, u64::saturating_add);
        if (manifest_limit && objects.len() >= photocraft_party::MAX_ASSETS) || total > photocraft_party::MAX_PROJECT_BYTES {
            return Err("Submission exceeds the retained asset budget. All local drawing and replay remain saved.".into());
        }
        objects.insert(asset.hash, bytes);
    }
    Ok(asset)
}
pub(crate) fn checkpoint(objects: &mut BTreeMap<AssetHash, Vec<u8>>, doc: &Document) -> std::result::Result<CheckpointRef, String> {
    let bytes = photocraft_format::save_to_bytes(doc, &Default::default()).map_err(|e| e.to_string())?;
    let id = CheckpointId::new(&short_hash(&bytes)?).map_err(|e| e.to_string())?;
    Ok(CheckpointRef { id, asset: add_bounded(objects, bytes, false)? })
}
pub(crate) fn pack_history(objects: &mut BTreeMap<AssetHash, Vec<u8>>, keep: [AssetHash; 2]) -> std::result::Result<Vec<AssetRef>, String> {
    let history = std::mem::take(objects);
    let mut group = Vec::new();
    let mut size = 10u64;
    let mut packs = Vec::new();
    for (hash, bytes) in history {
        if keep.contains(&hash) {
            add(objects, bytes)?;
            continue;
        }
        let entry = AssetRef { hash, bytes: bytes.len() as u64 };
        if size.saturating_add(72).saturating_add(entry.bytes) > photocraft_party::MAX_ASSET_BYTES && !group.is_empty() {
            let pack = photocraft_party::replay_artifact::pack_checkpoints(&group).map_err(|e| e.to_string())?;
            packs.push(add(objects, pack)?);
            group.clear();
            size = 10;
        }
        // A checkpoint close to the object limit cannot fit a framing header; retain it directly.
        if entry.bytes > photocraft_party::MAX_ASSET_BYTES - 82 {
            add(objects, bytes)?;
            continue;
        }
        size = size.saturating_add(72).saturating_add(entry.bytes);
        group.push((entry, bytes));
    }
    if !group.is_empty() {
        packs.push(add(objects, photocraft_party::replay_artifact::pack_checkpoints(&group).map_err(|e| e.to_string())?)?);
    }
    Ok(packs)
}
fn png(width: u32, height: u32, pixels: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes).write_image(pixels, width, height, image::ExtendedColorType::Rgba8).map_err(|e| e.to_string())?;
    Ok(bytes)
}

struct SampledKeyframe {
    summary: RevisionSummary,
    checkpoint: CheckpointRef,
    bytes: Vec<u8>,
    json_transfer_bytes: u64,
}

fn checkpoint_ref_from_verified_bytes(asset: AssetRef, bytes: &[u8]) -> std::result::Result<CheckpointRef, String> {
    if bytes.len() as u64 != asset.bytes {
        return Err("Stored checkpoint length mismatch; preserve this local draft for recovery".into());
    }
    asset.validate().map_err(|_| {
        "This drawing's editable checkpoint exceeds the 64 MiB single-object upload limit; merge or simplify heavy imported layers in your saved local draft and try again."
            .to_string()
    })?;
    let id = CheckpointId::new(&short_hash(bytes)?).map_err(|e| e.to_string())?;
    Ok(CheckpointRef { id, asset })
}

fn encode_checkpoint_bytes(doc: &Document) -> std::result::Result<(CheckpointRef, Vec<u8>), String> {
    let bytes = photocraft_format::save_to_bytes(doc, &Default::default()).map_err(|e| e.to_string())?;
    let asset = AssetRef { hash: AssetHash::new(&hash(&bytes)).map_err(|e| e.to_string())?, bytes: bytes.len() as u64 };
    let checkpoint = checkpoint_ref_from_verified_bytes(asset, &bytes)?;
    Ok((checkpoint, bytes))
}

/// Upper-bound the JSON outbox size produced when `worker::submit` chunks `bytes` into
/// `Operation::Upload` requests (`serde_json` encodes each `u8` as `1..=3` ASCII digits + `,`).
pub(crate) fn upload_transfer_json_bytes(bytes: &[u8]) -> u64 {
    if bytes.is_empty() {
        return 0;
    }
    let chunks = bytes.len().div_ceil(photocraft_party::protocol::CHUNK_BYTES) as u64;
    let body_digits: u64 = bytes
        .iter()
        .map(|&b| {
            if b < 10 {
                2u64
            } else if b < 100 {
                3u64
            } else {
                4u64
            }
        })
        .sum();
    chunks.saturating_mul(RPC_UPLOAD_HEADER_OVERHEAD).saturating_add(body_digits)
}

fn upload_chunk_ops(bytes_len: usize) -> usize {
    bytes_len.div_ceil(photocraft_party::protocol::CHUNK_BYTES)
}

fn check_submission_limits(
    objects: &BTreeMap<AssetHash, Vec<u8>>,
    skip_upload: Option<AssetHash>,
    extra_uploads: &[&[u8]],
    submission_json_bytes: usize,
    freeze: bool,
) -> std::result::Result<(), String> {
    if objects.is_empty() || objects.len() > photocraft_party::MAX_ASSETS {
        return Err("Submission exceeds the 256-object limit; your saved local draft is preserved.".into());
    }
    if submission_json_bytes.saturating_add(RPC_APPLY_ENVELOPE_OVERHEAD) > photocraft_party::MAX_MESSAGE_BYTES {
        return Err("Submission metadata exceeds the 256 KiB room request limit; your saved local draft is preserved.".into());
    }
    let mut raw_total = 0u64;
    let mut ops_total = usize::from(freeze).saturating_add(1);
    let apply_count = u64::from(freeze).saturating_add(1);
    let mut outbox_json_total = apply_count.saturating_mul((submission_json_bytes.saturating_add(RPC_APPLY_ENVELOPE_OVERHEAD)) as u64);
    for bytes in objects.iter().filter(|(h, _)| skip_upload != Some(**h)).map(|(_, b)| b.as_slice()).chain(extra_uploads.iter().copied()) {
        let len = bytes.len() as u64;
        if len == 0 || len > photocraft_party::MAX_ASSET_BYTES {
            return Err(
                "This drawing exceeds the 64 MiB single-object upload limit; merge or simplify heavy imported layers in your saved local draft and try again."
                    .into(),
            );
        }
        raw_total = raw_total.saturating_add(len);
        ops_total = ops_total.saturating_add(upload_chunk_ops(bytes.len()));
        outbox_json_total = outbox_json_total.saturating_add(upload_transfer_json_bytes(bytes));
    }
    if raw_total > photocraft_party::MAX_PROJECT_BYTES {
        return Err("Submission exceeds the 512 MiB room storage budget; your saved local draft is preserved.".into());
    }
    if ops_total > MAX_SUBMISSION_OPERATIONS {
        return Err(
            "This drawing exceeds the room upload chunk limit (8,190 operations); merge or simplify heavy imported layers in your saved local draft and try again."
                .into(),
        );
    }
    if outbox_json_total > MAX_OUTBOX_PENDING_BYTES {
        return Err(
            "This drawing exceeds the 384 MiB pending transfer queue budget; merge or simplify heavy imported layers in your saved local draft and try again."
                .into(),
        );
    }
    Ok(())
}

fn replay_kind_label(kind: ReplayKind) -> &'static str {
    match kind {
        ReplayKind::Baseline => "baseline",
        ReplayKind::Resolved => "resolved",
        ReplayKind::Checkpoint => "checkpoint",
        ReplayKind::Undo => "undo",
        ReplayKind::Redo => "redo",
    }
}

pub(crate) fn sample_intermediate_revisions(final_revision: u64, max_intermediates: usize) -> Vec<u64> {
    if final_revision <= 2 || max_intermediates == 0 {
        return Vec::new();
    }
    let available = final_revision - 2;
    if available <= max_intermediates as u64 {
        return (2..final_revision).collect();
    }
    let slots = (max_intermediates as u128).saturating_add(1);
    let span = (final_revision - 1) as u128;
    let mut selected = Vec::with_capacity(max_intermediates);
    for step in 1..=max_intermediates {
        let numerator = (step as u128).saturating_mul(span).saturating_add(slots / 2);
        let revision = 1u64.saturating_add((numerator / slots) as u64).clamp(2, final_revision - 1);
        if selected.last().copied() != Some(revision) {
            selected.push(revision);
        }
    }
    selected
}

fn sample_indices(len: usize, target: usize) -> Vec<usize> {
    if target == 0 || len == 0 {
        return Vec::new();
    }
    if target >= len {
        return (0..len).collect();
    }
    let slots = target.saturating_add(1);
    let span = len.saturating_add(1);
    let mut indices = Vec::with_capacity(target);
    for step in 1..=target {
        let index = step.saturating_mul(span).saturating_add(slots / 2) / slots;
        let clamped = index.saturating_sub(1).min(len - 1);
        if indices.last().copied() != Some(clamped) {
            indices.push(clamped);
        }
    }
    indices
}

fn flatten_intermediate_keyframe(doc: &Document) -> std::result::Result<Document, String> {
    let rendered = render_doc_srgb_rgba8(doc)?;
    let mut flat = Document::new("Replay keyframe", doc.size, ColorMode::Rgb, SampleType::U8);
    flat.id = doc.id;
    flat.icc_profile = None;
    let mut surface = photocraft_raster::Surface::new(photocraft_color::PixelFormat::RGBA8);
    write_rgba8_to_surface(&mut surface, doc.size.width, doc.size.height, &rendered)?;
    let mut layer = Layer::raster("Keyframe", flat.pixel_format());
    layer.id = photocraft_doc::LayerId(1);
    layer.content = LayerContent::Raster(surface);
    flat.layers.push(layer);
    Ok(flat)
}

struct MandatoryBudget {
    raw_bytes: u64,
    chunk_ops: usize,
    outbox_json_bytes: u64,
    asset_count: usize,
}

fn select_bounded_intermediates(candidates: Vec<SampledKeyframe>, keep: [AssetHash; 2], mandatory: &MandatoryBudget) -> Vec<SampledKeyframe> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut target = candidates.len();
    loop {
        let indices = sample_indices(candidates.len(), target);
        let mut unique = BTreeMap::new();
        for &idx in &indices {
            if let Some(item) = candidates.get(idx) {
                let hash = item.checkpoint.asset.hash;
                if !keep.contains(&hash) {
                    unique.entry(hash).or_insert((item.checkpoint.asset.bytes, item.json_transfer_bytes));
                }
            }
        }
        let pack_bytes = if unique.is_empty() { 0 } else { unique.values().fold(10u64, |sum, &(bytes, _)| sum.saturating_add(72).saturating_add(bytes)) };
        let pack_json_bytes: u64 = unique.values().fold(if unique.is_empty() { 0 } else { 1024 }, |sum, &(bytes, json_bytes)| {
            let _ = bytes;
            sum.saturating_add(360).saturating_add(json_bytes)
        });
        let pack_chunks = if pack_bytes == 0 { 0 } else { upload_chunk_ops(pack_bytes as usize) };
        let manifest_est = ((indices.len().saturating_add(2) as u64).saturating_mul(320)).saturating_add(2048);
        let manifest_chunks = upload_chunk_ops(manifest_est as usize);
        let manifest_json = manifest_est.saturating_mul(4).saturating_add((manifest_chunks as u64).saturating_mul(RPC_UPLOAD_HEADER_OVERHEAD));
        let extra_assets = usize::from(pack_bytes > 0).saturating_add(1);

        let fits = pack_bytes <= MAX_PARTY_REPLAY_PACK_BYTES
            && mandatory.asset_count.saturating_add(extra_assets) <= photocraft_party::MAX_ASSETS
            && mandatory.raw_bytes.saturating_add(pack_bytes).saturating_add(manifest_est) <= photocraft_party::MAX_PROJECT_BYTES
            && mandatory.chunk_ops.saturating_add(pack_chunks).saturating_add(manifest_chunks) <= MAX_SUBMISSION_OPERATIONS
            && mandatory.outbox_json_bytes.saturating_add(pack_json_bytes).saturating_add(manifest_json) <= MAX_OUTBOX_PENDING_BYTES;
        if fits {
            let keep_set: std::collections::BTreeSet<usize> = indices.into_iter().collect();
            return candidates.into_iter().enumerate().filter(|(idx, _)| keep_set.contains(idx)).map(|(_, item)| item).collect();
        }
        if target <= 1 {
            return Vec::new();
        }
        target /= 2;
    }
}

fn make_replay_step(
    project: ProjectId,
    step_revision: u64,
    summary: &RevisionSummary,
    checkpoint: CheckpointRef,
) -> std::result::Result<ReplayArtifactStep, String> {
    let event = EventId::new(&short_hash(format!("{}:{}:event", project.as_str(), summary.revision).as_bytes())?).map_err(|e| e.to_string())?;
    Ok(ReplayArtifactStep {
        event,
        revision: step_revision,
        elapsed_ms: summary.elapsed_ms,
        command: summary.command.clone(),
        params: json!({}),
        kind: replay_kind_label(summary.kind).into(),
        checkpoint,
    })
}

pub(crate) fn prepare(store: &Store, request: &PrepareRequest) -> std::result::Result<Prepared, String> {
    if request.revision == 0 || request.revision > photocraft_party::MAX_REPLAY_EVENTS {
        return Err("Replay revision exceeds the submission limit".into());
    }
    // 1. Inspect endpoint revision metadata first before reading or decoding `.pcraft` blobs.
    let baseline_meta = store.revision_summary(request.project, 1).map_err(|e| e.to_string())?;
    baseline_meta
        .checkpoint
        .validate()
        .map_err(|_| "This drawing's baseline checkpoint exceeds the 64 MiB single-object upload limit; your saved local draft is preserved.".to_string())?;
    if request.revision > 1 {
        let final_meta = store.revision_summary(request.project, request.revision).map_err(|e| e.to_string())?;
        final_meta.checkpoint.validate().map_err(|_| {
            "This drawing's editable checkpoint exceeds the 64 MiB single-object upload limit; merge or simplify heavy imported layers in your saved local draft and try again."
                .to_string()
        })?;
    }

    let (baseline_doc, baseline_bytes, baseline_summary) = store.load_revision_bytes(request.project, 1).map_err(|e| e.to_string())?;
    request
        .mode
        .validate_extent(photocraft_party::ImageExtent { width: baseline_doc.size.width, height: baseline_doc.size.height })
        .map_err(|_| "A retained replay step has unsupported canvas dimensions; preserve this local draft for recovery".to_string())?;
    let baseline = checkpoint_ref_from_verified_bytes(baseline_summary.checkpoint, &baseline_bytes)?;

    let baseline_bg_source = baseline_doc.background().and_then(|l| parse_background_source_hash(l.xmp.as_deref()));
    let (final_doc, final_summary, final_checkpoint, final_bytes, bg_unchanged) = if request.revision == 1 {
        let bytes = baseline_bytes.clone();
        let has_bg = baseline_doc.background().is_some();
        (baseline_doc, None, baseline, bytes, has_bg)
    } else {
        let (doc, bytes, summary) = store.load_revision_bytes(request.project, request.revision).map_err(|e| e.to_string())?;
        request.mode.validate_extent(photocraft_party::ImageExtent { width: doc.size.width, height: doc.size.height }).map_err(|_| {
            "The assigned drawing's dimensions changed outside the supported assignment bounds; preserve this draft and restore a valid canvas size".to_string()
        })?;
        let checkpoint_ref = checkpoint_ref_from_verified_bytes(summary.checkpoint, &bytes)?;
        let unchanged = animation_background_unchanged(&baseline_doc, &doc);
        drop(baseline_doc);
        (doc, Some(summary), checkpoint_ref, bytes, unchanged)
    };
    let (width, height) = (final_doc.size.width, final_doc.size.height);

    let rendered_pixels = render_doc_srgb_rgba8(&final_doc)?;
    let image_bytes = png(width, height, &rendered_pixels)?;
    let seam_bytes = if request.mode == Mode::ExquisiteCorpse {
        let seam_rows = photocraft_party::CORPSE_SEAM_HEIGHT;
        let top = height.checked_sub(seam_rows).ok_or("Seam bounds")?;
        let offset = usize::try_from(u64::from(top) * u64::from(width) * 4).map_err(|_| "Seam bounds")?;
        Some(png(width, seam_rows, rendered_pixels.get(offset..).ok_or("Seam bounds")?)?)
    } else {
        None
    };

    // Extract optional persistent Animation `background` (deduped against `inherited_background`
    // and omitted when blank white/transparent) and `foreground` (all layers above `Background`).
    let (background_ref, background_bytes) =
        extract_animation_background(&final_doc, request.mode, request.inherited_background, bg_unchanged, baseline_bg_source)?;
    let (foreground_ref, foreground_bytes) = extract_animation_foreground(&final_doc, request.mode)?;

    // Never re-upload the inherited background asset unless `foreground` happens to have the exact
    // same bytes (the server requires strict author ownership on `foreground`).
    let skip_upload = request.inherited_background.map(|asset| asset.hash).filter(|&h| foreground_ref.is_none_or(|fg| fg.hash != h));

    let guide_payload: Option<(AssetRef, Vec<u8>)> = if request.allow_guide && matches!(request.mode, Mode::Animation { .. }) {
        if let Some(raw_guide) = store.load_guide(request.project).map_err(|e| e.to_string())? {
            let rgba = super::guide::decode_canonical_guide_rgba8(&raw_guide)?;
            if super::guide::rgba_has_alpha(&rgba) {
                let canonical = png(photocraft_party::ANIMATION_WIDTH, photocraft_party::ANIMATION_HEIGHT, &rgba)?;
                if canonical.len() as u64 > photocraft_party::MAX_GUIDE_BYTES {
                    return Err("Animation guide exceeds the 8 MiB limit; simplify or clear the guide and retry.".into());
                }
                let guide_ref = AssetRef { hash: AssetHash::new(&hash(&canonical)).map_err(|e| e.to_string())?, bytes: canonical.len() as u64 };
                Some((guide_ref, canonical))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    // 2. Verify the mandatory final drawing payload (endpoints + rendered PNG/seam/guide + transfer overhead)
    // fits within all limits BEFORE loading or flattening any intermediate replay checkpoints.
    let mut mandatory_objects = BTreeMap::new();
    let _ = add(&mut mandatory_objects, baseline_bytes.clone())?;
    let _ = add(&mut mandatory_objects, final_bytes.clone())?;
    let _ = add(&mut mandatory_objects, image_bytes.clone())?;
    if let Some(seam) = &seam_bytes {
        let _ = add(&mut mandatory_objects, seam.clone())?;
    }
    let mut mandatory_extra: Vec<&[u8]> = Vec::new();
    let mut mandatory_extra_hashes: Vec<AssetHash> = Vec::new();
    for (asset_ref, maybe_bytes) in [
        (background_ref, background_bytes.as_deref()),
        (foreground_ref, foreground_bytes.as_deref()),
        (guide_payload.as_ref().map(|(r, _)| *r), guide_payload.as_ref().map(|(_, b)| b.as_slice())),
    ] {
        if let (Some(asset_ref), Some(bytes)) = (asset_ref, maybe_bytes)
            && !mandatory_objects.contains_key(&asset_ref.hash)
            && skip_upload != Some(asset_ref.hash)
            && !mandatory_extra_hashes.contains(&asset_ref.hash)
        {
            mandatory_extra_hashes.push(asset_ref.hash);
            mandatory_extra.push(bytes);
        }
    }
    let apply_count = u64::from(request.freeze).saturating_add(1);
    let est_submission_json = 4096usize.saturating_add(request.note.len());
    check_submission_limits(&mandatory_objects, skip_upload, &mandatory_extra, est_submission_json, request.freeze)?;
    let uploaded_mandatory =
        || mandatory_objects.iter().filter(|(h, _)| skip_upload != Some(**h)).map(|(_, b)| b.as_slice()).chain(mandatory_extra.iter().copied());
    let mandatory_budget = MandatoryBudget {
        raw_bytes: uploaded_mandatory().map(|b| b.len() as u64).fold(0u64, u64::saturating_add),
        chunk_ops: uploaded_mandatory().map(|b| upload_chunk_ops(b.len())).fold(usize::from(request.freeze).saturating_add(1), usize::saturating_add),
        outbox_json_bytes: uploaded_mandatory()
            .map(upload_transfer_json_bytes)
            .fold(apply_count.saturating_mul((est_submission_json.saturating_add(RPC_APPLY_ENVELOPE_OVERHEAD)) as u64), u64::saturating_add),
        asset_count: mandatory_objects.len(),
    };
    drop(mandatory_objects);

    // 3. Sample intermediate revision metadata first; deduplicate identical stored checkpoint hashes
    // so unchanged/undone steps avoid redundant `.pcraft` blob loads and flattening.
    let max_intermediates = MAX_PARTY_REPLAY_STEPS.saturating_sub(2);
    let sampled_revisions = sample_intermediate_revisions(request.revision, max_intermediates);
    let mut sampled_summaries = Vec::with_capacity(sampled_revisions.len());
    for source_revision in sampled_revisions {
        sampled_summaries.push(store.revision_summary(request.project, source_revision).map_err(|e| e.to_string())?);
    }
    let mut flattened_cache: BTreeMap<AssetHash, (CheckpointRef, Vec<u8>, u64)> = BTreeMap::new();
    let mut candidates = Vec::with_capacity(sampled_summaries.len());
    for summary in sampled_summaries {
        let (checkpoint_ref, bytes, json_transfer_bytes) = if summary.checkpoint.hash == baseline.asset.hash {
            (baseline, baseline_bytes.clone(), 0)
        } else if summary.checkpoint.hash == final_checkpoint.asset.hash {
            (final_checkpoint, final_bytes.clone(), 0)
        } else if let Some((cached_ref, cached_bytes, cached_json)) = flattened_cache.get(&summary.checkpoint.hash) {
            (*cached_ref, cached_bytes.clone(), *cached_json)
        } else {
            let (doc, _) = store.load_revision(request.project, summary.revision).map_err(|e| e.to_string())?;
            if request.mode.validate_extent(photocraft_party::ImageExtent { width: doc.size.width, height: doc.size.height }).is_err() {
                // Skip intermediate steps with transient non-matching dimensions once the final canvas size is restored.
                continue;
            }
            let flattened = flatten_intermediate_keyframe(&doc)?;
            let (checkpoint_ref, bytes) = encode_checkpoint_bytes(&flattened)?;
            let json_bytes = upload_transfer_json_bytes(&bytes);
            flattened_cache.insert(summary.checkpoint.hash, (checkpoint_ref, bytes.clone(), json_bytes));
            (checkpoint_ref, bytes, json_bytes)
        };
        candidates.push(SampledKeyframe { summary, checkpoint: checkpoint_ref, bytes, json_transfer_bytes });
    }
    drop(flattened_cache);

    let retained_intermediates = select_bounded_intermediates(candidates, [baseline.asset.hash, final_checkpoint.asset.hash], &mandatory_budget);

    let mut objects = BTreeMap::new();
    add_bounded(&mut objects, baseline_bytes, false)?;
    if final_checkpoint.asset.hash != baseline.asset.hash {
        add_bounded(&mut objects, final_bytes, false)?;
    }
    for item in &retained_intermediates {
        if !objects.contains_key(&item.checkpoint.asset.hash) {
            add_bounded(&mut objects, item.bytes.clone(), false)?;
        }
    }

    let replay_id = ReplayId::new(&short_hash(format!("{}:{}", request.project.as_str(), request.revision).as_bytes())?).map_err(|e| e.to_string())?;
    let mut artifact = ReplayArtifact { schema_version: 1, replay: replay_id, project: request.project, packs: Vec::new(), steps: Vec::new() };
    let mut metadata_bytes = 4096u64;
    let push_step = |steps: &mut Vec<ReplayArtifactStep>, metadata_bytes: &mut u64, step: ReplayArtifactStep| -> std::result::Result<(), String> {
        *metadata_bytes = metadata_bytes.saturating_add(serde_json::to_vec(&step).map_err(|e| e.to_string())?.len() as u64 + 1);
        if *metadata_bytes > photocraft_party::MAX_ASSET_BYTES {
            return Err("Replay package exceeds 64 MiB; local history is retained".into());
        }
        steps.push(step);
        Ok(())
    };
    push_step(&mut artifact.steps, &mut metadata_bytes, make_replay_step(request.project, 1, &baseline_summary, baseline)?)?;
    for item in retained_intermediates {
        let next_revision = (artifact.steps.len() as u64).saturating_add(1);
        push_step(&mut artifact.steps, &mut metadata_bytes, make_replay_step(request.project, next_revision, &item.summary, item.checkpoint)?)?;
    }
    if let Some(summary) = final_summary.as_ref() {
        let next_revision = (artifact.steps.len() as u64).saturating_add(1);
        push_step(&mut artifact.steps, &mut metadata_bytes, make_replay_step(request.project, next_revision, summary, final_checkpoint)?)?;
    }

    let last = artifact.steps.last().ok_or("Missing final replay step")?;
    let step_count = artifact.steps.len() as u64;
    let end_event = (step_count > 1).then_some(last.event);
    let duration_ms = last.elapsed_ms;
    artifact.packs = pack_history(&mut objects, [baseline.asset.hash, final_checkpoint.asset.hash])?;
    let manifest = add(&mut objects, serde_json::to_vec(&artifact).map_err(|e| e.to_string())?)?;
    let image = add(&mut objects, image_bytes)?;
    let seam = match seam_bytes {
        Some(bytes) => Some(add(&mut objects, bytes)?),
        None => None,
    };

    let (guide, guide_upload) = match guide_payload {
        Some((guide_ref, bytes)) => {
            if objects.contains_key(&guide_ref.hash)
                || background_ref.is_some_and(|bg| bg.hash == guide_ref.hash)
                || foreground_ref.is_some_and(|fg| fg.hash == guide_ref.hash)
            {
                return Err("Animation guide matches an existing submission artifact; modify or clear the guide layer and retry.".into());
            }
            (Some(guide_ref), Some(bytes))
        }
        None => (None, None),
    };
    let mut extra_uploads: BTreeMap<AssetHash, Vec<u8>> = BTreeMap::new();
    for (asset_ref, maybe_bytes) in [(background_ref, background_bytes), (foreground_ref, foreground_bytes), (guide, guide_upload)] {
        if let (Some(asset_ref), Some(bytes)) = (asset_ref, maybe_bytes)
            && !objects.contains_key(&asset_ref.hash)
            && skip_upload != Some(asset_ref.hash)
        {
            extra_uploads.entry(asset_ref.hash).or_insert(bytes);
        }
    }

    let submission = Submission {
        id: SubmissionId::new(&short_hash(
            format!(
                "{}:{}:{}:{}:{}:submission",
                request.assignment.game.as_str(),
                request.assignment.chain,
                request.assignment.round,
                request.project.as_str(),
                request.revision
            )
            .as_bytes(),
        )?)
        .map_err(|e| e.to_string())?,
        assignment: request.assignment,
        author: request.author,
        project: request.project,
        revision: step_count,
        image,
        checkpoint: final_checkpoint,
        replay: ReplayRef { id: replay_id, manifest: Some(manifest), baseline, end_event, event_count: step_count - 1, duration_ms },
        assets: objects.iter().map(|(hash, bytes)| AssetRef { hash: *hash, bytes: bytes.len() as u64 }).collect(),
        note: request.note.clone(),
        seam,
        extent: Some(photocraft_party::ImageExtent { width, height }),
        guide,
        background: background_ref,
        foreground: foreground_ref,
    };
    submission.validate().map_err(|e| e.to_string())?;
    artifact.validate(&submission).map_err(|e| e.to_string())?;
    let submission_json_bytes = serde_json::to_vec(&submission).map_err(|e| e.to_string())?.len();
    let extra_slices: Vec<&[u8]> = extra_uploads.values().map(Vec::as_slice).collect();
    check_submission_limits(&objects, skip_upload, &extra_slices, submission_json_bytes, request.freeze)?;
    let mut upload_assets: Vec<Vec<u8>> = objects.into_iter().filter(|(h, _)| skip_upload != Some(*h)).map(|(_, bytes)| bytes).collect();
    upload_assets.extend(extra_uploads.into_values());
    Ok(Prepared { submission, assets: upload_assets, local_revision: request.revision, freeze: request.freeze })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn package_converts_linear_color_before_png_but_retains_native_profile_and_depth() {
        for depth in [SampleType::U8, SampleType::U16, SampleType::F32] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::open(dir.path().join("drafts.sqlite3"), Default::default()).unwrap();
            let project = photocraft_local_store::fresh_project_id().unwrap();
            let mut doc = Document::with_background("Linear gray", Size { width: 1024, height: 512 }, ColorMode::Rgb, depth, Color::rgb(0.5, 0.5, 0.5));
            let profile = photocraft_cms::Builtin::LinearSrgb.profile().to_bytes();
            doc.icc_profile = Some(profile.clone());
            store
                .save(&SaveRequest {
                    project,
                    expected_revision: 0,
                    request_id: photocraft_local_store::fresh_event_id().unwrap(),
                    title: "Linear gray".into(),
                    document: doc,
                    event: ReplayRecord { schema_version: 1, command: "file.new".into(), params: json!({}), elapsed_ms: 0, kind: ReplayKind::Baseline },
                })
                .unwrap();
            let request = PrepareRequest {
                assignment: AssignmentId { game: photocraft_party::GameId::new("11111111111111111111111111111111").unwrap(), chain: 0, round: 0 },
                author: ParticipantId::new("22222222222222222222222222222222").unwrap(),
                project,
                revision: 1,
                mode: Mode::ExquisiteCorpse,
                note: String::new(),
                freeze: false,
                allow_guide: false,
                inherited_background: None,
            };
            let prepared = prepare(&store, &request).unwrap();
            for asset in [prepared.submission.image, prepared.submission.seam.unwrap()] {
                let bytes = prepared.assets.iter().find(|b| hash(b) == asset.hash.as_str()).unwrap();
                let png = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).unwrap().into_rgba8();
                assert_eq!(png.get_pixel(0, 0).0, [188, 188, 188, 255], "{depth:?}");
            }
            let checkpoint = prepared.assets.iter().find(|b| hash(b) == prepared.submission.checkpoint.asset.hash.as_str()).unwrap();
            let reopened = photocraft_format::load_from_bytes(checkpoint).unwrap();
            assert_eq!(reopened.depth, depth);
            assert_eq!(reopened.icc_profile, Some(profile));
            assert!((photocraft_compose::flatten(&reopened).px[0][0] - 0.5).abs() < 0.003);
        }
    }
    #[test]
    fn hundreds_of_retained_edits_fit_bounded_replay_packs() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("drafts.sqlite3"), Default::default()).unwrap();
        let project = photocraft_local_store::fresh_project_id().unwrap();
        let mut document = open(&mut store, project, Mode::ExquisiteCorpse).unwrap().document;
        for revision in 2..=270 {
            document.layers.get_mut(0).unwrap().name = format!("Edit {revision}");
            store
                .save(&SaveRequest {
                    project,
                    expected_revision: revision - 1,
                    request_id: photocraft_local_store::fresh_event_id().unwrap(),
                    title: "Room drawing".into(),
                    document: document.clone(),
                    event: ReplayRecord {
                        schema_version: 1,
                        command: "layer.rename".into(),
                        params: json!({"name":format!("Edit {revision}")}),
                        elapsed_ms: revision,
                        kind: ReplayKind::Resolved,
                    },
                })
                .unwrap();
        }
        let req = PrepareRequest {
            assignment: AssignmentId { game: photocraft_party::GameId::new("11111111111111111111111111111111").unwrap(), chain: 0, round: 0 },
            author: ParticipantId::new("22222222222222222222222222222222").unwrap(),
            project,
            revision: 270,
            mode: Mode::ExquisiteCorpse,
            note: String::new(),
            freeze: false,
            allow_guide: false,
            inherited_background: None,
        };
        let prepared = prepare(&store, &req).unwrap();
        assert_eq!(prepared.local_revision, 270);
        assert!(prepared.assets.len() < 10);
        assert_eq!(prepared.submission.revision, MAX_PARTY_REPLAY_STEPS as u64);
        assert_eq!(prepared.submission.replay.event_count, (MAX_PARTY_REPLAY_STEPS - 1) as u64);
        assert_eq!(prepared.submission.replay.duration_ms, 270);
        let manifest = prepared.submission.replay.manifest.unwrap();
        let bytes = prepared.assets.iter().find(|bytes| hash(bytes) == manifest.hash.as_str()).unwrap();
        let artifact = ReplayArtifact::decode(bytes, &prepared.submission).unwrap();
        assert_eq!(artifact.steps.len(), MAX_PARTY_REPLAY_STEPS);
        assert!(artifact.steps.iter().all(|step| step.params == json!({})));
        let packed = artifact
            .packs
            .iter()
            .map(|pack| {
                let bytes = prepared.assets.iter().find(|bytes| hash(bytes) == pack.hash.as_str()).unwrap();
                photocraft_party::replay_artifact::unpack_checkpoints(bytes).unwrap().len()
            })
            .sum::<usize>();
        assert!((1..=MAX_PARTY_REPLAY_STEPS - 2).contains(&packed));
        let final_bytes = prepared.assets.iter().find(|bytes| hash(bytes) == prepared.submission.checkpoint.asset.hash.as_str()).unwrap();
        let final_doc = photocraft_format::load_from_bytes(final_bytes).unwrap();
        assert_eq!(final_doc.layers[0].name, "Edit 270");
        assert_eq!(store.load(project).unwrap().info.revision, 270, "local store retains full history");
    }
    #[test]
    fn assigned_draft_reopens_and_package_retains_exact_history_and_seam() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("drafts.sqlite3"), Default::default()).unwrap();
        let project = photocraft_local_store::fresh_project_id().unwrap();
        let baseline = open(&mut store, project, Mode::ExquisiteCorpse).unwrap();
        let mut doc = baseline.document.clone();
        doc.layers.get_mut(0).unwrap().name = "Renamed, then undone".into();
        let change = SaveRequest {
            project,
            expected_revision: 1,
            request_id: photocraft_local_store::fresh_event_id().unwrap(),
            title: "Room drawing".into(),
            document: doc.clone(),
            event: ReplayRecord {
                schema_version: 1,
                command: "layer.rename".into(),
                params: json!({"name":"Renamed, then undone"}),
                elapsed_ms: 100,
                kind: ReplayKind::Resolved,
            },
        };
        store.save(&change).unwrap();
        let mut undo = change;
        undo.expected_revision = 2;
        undo.request_id = photocraft_local_store::fresh_event_id().unwrap();
        undo.document = baseline.document;
        undo.event = ReplayRecord { schema_version: 1, command: "edit.undo".into(), params: json!({}), elapsed_ms: 200, kind: ReplayKind::Undo };
        store.save(&undo).unwrap();
        assert_eq!(open(&mut store, project, Mode::ExquisiteCorpse).unwrap().info.revision, 3);
        let req = PrepareRequest {
            assignment: AssignmentId { game: photocraft_party::GameId::new("11111111111111111111111111111111").unwrap(), chain: 0, round: 0 },
            author: ParticipantId::new("22222222222222222222222222222222").unwrap(),
            project,
            revision: 3,
            mode: Mode::ExquisiteCorpse,
            note: "metadata only".into(),
            freeze: false,
            allow_guide: false,
            inherited_background: None,
        };
        let package = prepare(&store, &req).unwrap();
        let manifest = package.submission.replay.manifest.unwrap();
        let bytes = package.assets.iter().find(|bytes| hash(bytes) == manifest.hash.as_str()).unwrap();
        let artifact = ReplayArtifact::decode(bytes, &package.submission).unwrap();
        assert_eq!(artifact.steps.len(), 3);
        assert_eq!(artifact.steps[1].command, "layer.rename");
        assert_eq!(artifact.steps[2].kind, "undo");
        assert_eq!(artifact.steps[0].checkpoint.asset, artifact.steps[2].checkpoint.asset);
        assert_ne!(package.submission.seam.unwrap().hash, package.submission.image.hash);
        let mut bad = package.submission.clone();
        bad.replay.event_count = 1;
        assert!(artifact.validate(&bad).is_err());
        drop(store);
        let reopened = Store::open(dir.path().join("drafts.sqlite3"), Default::default()).unwrap();
        assert_eq!(reopened.load(project).unwrap().info.revision, 3);
    }

    fn anim_solid_png(rgba: [u8; 4]) -> (AssetRef, Vec<u8>) {
        let pixels = rgba.repeat((ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize);
        let bytes = png(ANIMATION_WIDTH, ANIMATION_HEIGHT, &pixels).unwrap();
        let asset = AssetRef { hash: AssetHash::new(&hash(&bytes)).unwrap(), bytes: bytes.len() as u64 };
        (asset, bytes)
    }

    fn anim_req(project: ProjectId, round: u8, revision: u64, allow_guide: bool, inherited_background: Option<AssetRef>, freeze: bool) -> PrepareRequest {
        PrepareRequest {
            assignment: AssignmentId { game: photocraft_party::GameId::new(&"11".repeat(16)).unwrap(), chain: 0, round },
            author: ParticipantId::new(&"22".repeat(16)).unwrap(),
            project,
            revision,
            mode: Mode::Animation { rotations: 2 },
            note: String::new(),
            freeze,
            allow_guide,
            inherited_background,
        }
    }

    fn save_rev(store: &mut Store, project: ProjectId, expected_revision: u64, doc: Document, cmd: &str) {
        store
            .save(&SaveRequest {
                project,
                expected_revision,
                request_id: photocraft_local_store::fresh_event_id().unwrap(),
                title: "Room drawing".into(),
                document: doc,
                event: ReplayRecord {
                    schema_version: 1,
                    command: cmd.into(),
                    params: json!({}),
                    elapsed_ms: expected_revision * 100,
                    kind: ReplayKind::Resolved,
                },
            })
            .unwrap();
    }

    #[test]
    fn animation_background_blank_dedup_edit_clear_hide_lock_guide_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("drafts.sqlite3");
        let mut store = Store::open(&db, Default::default()).unwrap();
        let mode = Mode::Animation { rotations: 2 };

        // 1. Round 0 starts with [Background (white), Layer 1 (transparent)]; untouched emits background=None.
        let p0 = photocraft_local_store::fresh_project_id().unwrap();
        let loaded0 = open_with_background(&mut store, p0, mode, None, None).unwrap();
        assert_eq!(loaded0.document.layers.len(), 2);
        assert!(loaded0.document.is_background(loaded0.document.layers[0].id));
        assert_eq!(loaded0.document.layers[1].name, "Layer 1");
        let pkg0 = prepare(&store, &anim_req(p0, 0, 1, false, None, false)).unwrap();
        assert_eq!(pkg0.submission.background, None);
        let (blank_fg_ref, _) = anim_solid_png([0, 0, 0, 0]);
        assert_eq!(pkg0.submission.foreground, Some(blank_fg_ref));

        // 2. Round 1 with required_background refuses when PNG bytes are not supplied.
        let (bg0_ref, bg0_bytes) = anim_solid_png([30, 120, 210, 255]);
        let p1 = photocraft_local_store::fresh_project_id().unwrap();
        assert!(open_with_background(&mut store, p1, mode, Some(bg0_ref), None).is_err());

        // Seeded open creates [Background (bg0 + XMP), Layer 1 (transparent)] and baseline replay step.
        let loaded1 = open_with_background(&mut store, p1, mode, Some(bg0_ref), Some((bg0_ref, &bg0_bytes))).unwrap();
        assert_eq!(loaded1.document.layers.len(), 2);
        assert_eq!(parse_background_source_hash(loaded1.document.layers[0].xmp.as_deref()), Some(bg0_ref.hash));

        // Blank foreground + unchanged inherited background: `image == bg0`, `background == Some(bg0)`,
        // and `bg0` is completely omitted from `prepared.assets`!
        let pkg1_blank = prepare(&store, &anim_req(p1, 1, 1, false, Some(bg0_ref), false)).unwrap();
        assert_eq!(pkg1_blank.submission.background, Some(bg0_ref));
        assert_eq!(pkg1_blank.submission.image, bg0_ref);
        assert_eq!(pkg1_blank.submission.foreground, Some(blank_fg_ref));
        assert!(pkg1_blank.assets.iter().all(|b| hash(b) != bg0_ref.hash.as_str()));

        // Toggle local hide + lock on Background without editing pixels: still dedups bg0!
        let mut doc_hidden = loaded1.document.clone();
        doc_hidden.layers[0].visible = false;
        doc_hidden.layers[0].locks.all = true;
        save_rev(&mut store, p1, 1, doc_hidden.clone(), "layer.setProps");
        let pkg1_hidden = prepare(&store, &anim_req(p1, 1, 2, false, Some(bg0_ref), false)).unwrap();
        assert_eq!(pkg1_hidden.submission.background, Some(bg0_ref));
        assert!(pkg1_hidden.assets.iter().all(|b| hash(b) != bg0_ref.hash.as_str()));

        // Paint foreground Layer 1 only + attach a guide: foreground has ONLY red pixels, image is red,
        // background stays bg0 (not uploaded), guide uploaded independently.
        let mut doc_fg = loaded1.document.clone();
        let (fg_red_ref, _) = anim_solid_png([240, 20, 40, 255]);
        let mut fg_surf = photocraft_raster::Surface::new(doc_fg.pixel_format());
        write_rgba8_to_surface(&mut fg_surf, ANIMATION_WIDTH, ANIMATION_HEIGHT, &[240, 20, 40, 255].repeat((ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize))
            .unwrap();
        doc_fg.layers[1].content = LayerContent::Raster(fg_surf);
        save_rev(&mut store, p1, 2, doc_fg.clone(), "edit.fill");
        let (guide_ref, guide_bytes) = anim_solid_png([10, 250, 10, 128]);
        store.save_guide(p1, &guide_bytes).unwrap();
        let pkg1_fg = prepare(&store, &anim_req(p1, 1, 3, true, Some(bg0_ref), false)).unwrap();
        assert_eq!(pkg1_fg.submission.background, Some(bg0_ref));
        assert_eq!(pkg1_fg.submission.foreground, Some(fg_red_ref));
        assert_eq!(pkg1_fg.submission.image, fg_red_ref);
        assert_eq!(pkg1_fg.submission.guide, Some(guide_ref));
        assert!(pkg1_fg.assets.iter().all(|b| hash(b) != bg0_ref.hash.as_str()));
        assert!(pkg1_fg.assets.iter().any(|b| hash(b) == fg_red_ref.hash.as_str()));
        assert!(pkg1_fg.assets.iter().any(|b| hash(b) == guide_ref.hash.as_str()));
        // Replay manifest starts at baseline revision 1 with `komaphone.animation.baseline`.
        let manifest_ref = pkg1_fg.submission.replay.manifest.unwrap();
        let manifest_bytes = pkg1_fg.assets.iter().find(|b| hash(b) == manifest_ref.hash.as_str()).unwrap();
        let artifact = ReplayArtifact::decode(manifest_bytes, &pkg1_fg.submission).unwrap();
        assert_eq!(artifact.steps[0].kind, "baseline");
        assert_eq!(artifact.steps[0].command, "komaphone.animation.baseline");
        let base_ckpt = pkg1_fg.assets.iter().find(|b| hash(b) == artifact.steps[0].checkpoint.asset.hash.as_str()).unwrap();
        let base_doc = photocraft_format::load_from_bytes(base_ckpt).unwrap();
        assert_eq!(parse_background_source_hash(base_doc.layers[0].xmp.as_deref()), Some(bg0_ref.hash));

        // Crash recovery: close and reopen SQLite store; `open_with_background` succeeds offline
        // (background_png: None) and `prepare` with `freeze: true` still dedups bg0.
        drop(store);
        let mut reopened = Store::open(&db, Default::default()).unwrap();
        let recovered = open_with_background(&mut reopened, p1, mode, Some(bg0_ref), None).unwrap();
        assert_eq!(recovered.info.revision, 3);
        let pkg1_freeze = prepare(&reopened, &anim_req(p1, 1, 3, true, Some(bg0_ref), true)).unwrap();
        assert!(pkg1_freeze.freeze);
        assert_eq!(pkg1_freeze.submission.background, Some(bg0_ref));
        assert!(pkg1_freeze.assets.iter().all(|b| hash(b) != bg0_ref.hash.as_str()));

        // Edit Background to bg1 (yellow): uploads new bg1!
        let mut doc_edit = doc_fg;
        let (bg1_ref, _) = anim_solid_png([255, 220, 0, 255]);
        let mut bg1_surf = photocraft_raster::Surface::new(doc_edit.pixel_format());
        write_rgba8_to_surface(&mut bg1_surf, ANIMATION_WIDTH, ANIMATION_HEIGHT, &[255, 220, 0, 255].repeat((ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize))
            .unwrap();
        doc_edit.layers[0].content = LayerContent::Raster(bg1_surf);
        save_rev(&mut reopened, p1, 3, doc_edit.clone(), "edit.fill");
        let pkg1_edit = prepare(&reopened, &anim_req(p1, 1, 4, false, Some(bg0_ref), false)).unwrap();
        assert_eq!(pkg1_edit.submission.background, Some(bg1_ref));
        assert!(pkg1_edit.assets.iter().any(|b| hash(b) == bg1_ref.hash.as_str()));

        // Clear Background back to pure white: sets background = None.
        let mut doc_white = doc_edit;
        let mut white_surf = photocraft_raster::Surface::new(doc_white.pixel_format());
        write_rgba8_to_surface(&mut white_surf, ANIMATION_WIDTH, ANIMATION_HEIGHT, &[255, 255, 255, 255].repeat((ANIMATION_WIDTH * ANIMATION_HEIGHT) as usize))
            .unwrap();
        doc_white.layers[0].content = LayerContent::Raster(white_surf);
        save_rev(&mut reopened, p1, 4, doc_white, "edit.fill");
        let pkg1_white = prepare(&reopened, &anim_req(p1, 1, 5, false, Some(bg0_ref), false)).unwrap();
        assert_eq!(pkg1_white.submission.background, None);
    }
}
