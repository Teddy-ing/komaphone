//! Versioned, platform-independent shared-canvas operations.
//!
//! This reducer verifies authorship and ordering, not service admission. The
//! authority must authenticate the profile/device and check current membership
//! and its epoch before accepting an operation. Shared canvases composite strokes,
//! media, and erasers in global chronological `created_revision` order on a single
//! shared paper surface; an eraser hides earlier marks from any author
//! non-destructively while `SetStrokeVisible` / `SetMediaVisible` stays author-local.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::LAYER_COUNT;
use crate::{CanvasId, OwnerId, RegionKey, Stroke, StrokeId};

pub mod archive_import;
pub mod cow_events;
pub mod cow_map;
pub mod event_codec;
pub mod media;
pub mod patch;
pub use archive_import::{ImportOrigin, ImportedActor};
pub use cow_events::{CowEventLog, EventRangeIter};
pub use cow_map::CowMap;
pub mod review;
mod stroke_copy;
pub mod tours;
pub use media::{MediaPlacement, SharedMedia};
pub use patch::{MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, PatchAssetRole, PatchKind, RasterPatch, SharedPatch};
pub use review::{Change, ReviewState};
pub use stroke_copy::{StrokeCopyTarget, StrokeProvenance, stroke_copy};
pub use tours::{Tour, TourFrame, TourStop};

pub const SHARED_SCHEMA: u32 = 1;
pub const SHARED_SCHEMA_BRUSH: u32 = 2;
pub const SHARED_SCHEMA_CREATIVE: u32 = 3;
pub const MAX_EVENT_PAGE: usize = 256;
pub const DEFAULT_MAX_PATCHES: usize = 16_384;
pub const MAX_PATCHES_HARD_LIMIT: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("Invalid shared canvas value: {0}")]
    Invalid(&'static str),
    #[error("Shared canvas limit reached: {0}; retain the local edit for recovery")]
    Limit(&'static str),
    #[error("This device cannot change another device's artwork")]
    Permission,
    #[error("Missing writer operation; expected sequence {expected}")]
    Sequence { expected: u64 },
    #[error("Missing canvas revision; expected revision {expected}")]
    Revision { expected: u64 },
    #[error("Metadata changed; retain the proposed value as a recovery variant (current revision {current})")]
    Conflict { current: u64 },
    #[error("Layer is locked")]
    LayerLocked,
    #[error("Layer transparent pixels are locked")]
    LayerAlphaLocked,
    #[error("An operation identity was reused with different content")]
    DuplicateMismatch,
    #[error("Unsupported shared canvas schema")]
    Schema,
    #[error(transparent)]
    Scene(#[from] crate::Error),
}
pub type Result<T> = std::result::Result<T, Error>;

macro_rules! identity {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(OwnerId);
        impl $name {
            pub fn new(value: &str) -> Result<Self> {
                Ok(Self(OwnerId::new(value)?))
            }
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }
    };
}
identity!(DeviceId);
identity!(OpId);
identity!(TourId);
identity!(MediaId);
identity!(SourceId);
identity!(PatchId);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerBlendMode {
    #[default]
    Normal,
    Darken,
    Multiply,
    ColorBurn,
    Lighten,
    Screen,
    ColorDodge,
    Overlay,
    SoftLight,
    HardLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

impl LayerBlendMode {
    pub const ALL: [Self; 16] = [
        Self::Normal,
        Self::Darken,
        Self::Multiply,
        Self::ColorBurn,
        Self::Lighten,
        Self::Screen,
        Self::ColorDodge,
        Self::Overlay,
        Self::SoftLight,
        Self::HardLight,
        Self::Difference,
        Self::Exclusion,
        Self::Hue,
        Self::Saturation,
        Self::Color,
        Self::Luminosity,
    ];

    pub const fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }

    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Darken => 1,
            Self::Multiply => 2,
            Self::ColorBurn => 3,
            Self::Lighten => 4,
            Self::Screen => 5,
            Self::ColorDodge => 6,
            Self::Overlay => 7,
            Self::SoftLight => 8,
            Self::HardLight => 9,
            Self::Difference => 10,
            Self::Exclusion => 11,
            Self::Hue => 12,
            Self::Saturation => 13,
            Self::Color => 14,
            Self::Luminosity => 15,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Darken => "Darken",
            Self::Multiply => "Multiply",
            Self::ColorBurn => "Color Burn",
            Self::Lighten => "Lighten",
            Self::Screen => "Screen",
            Self::ColorDodge => "Color Dodge",
            Self::Overlay => "Overlay",
            Self::SoftLight => "Soft Light",
            Self::HardLight => "Hard Light",
            Self::Difference => "Difference",
            Self::Exclusion => "Exclusion",
            Self::Hue => "Hue",
            Self::Saturation => "Saturation",
            Self::Color => "Color",
            Self::Luminosity => "Luminosity",
        }
    }

    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::Normal => "",
            Self::Darken => "Drk",
            Self::Multiply => "Mul",
            Self::ColorBurn => "Brn",
            Self::Lighten => "Ltn",
            Self::Screen => "Scr",
            Self::ColorDodge => "Ddg",
            Self::Overlay => "Ovl",
            Self::SoftLight => "Sft",
            Self::HardLight => "Hrd",
            Self::Difference => "Dif",
            Self::Exclusion => "Exc",
            Self::Hue => "Hue",
            Self::Saturation => "Sat",
            Self::Color => "Col",
            Self::Luminosity => "Lum",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldLayer {
    pub id: u8,
    pub name: String,
    pub opacity: f32,
    pub locked: bool,
    #[serde(default, skip_serializing_if = "LayerBlendMode::is_normal")]
    pub blend_mode: LayerBlendMode,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub lock_alpha: bool,
}

impl WorldLayer {
    pub fn validate(&self, expected_id: u8) -> Result<()> {
        if self.id != expected_id || usize::from(self.id) >= LAYER_COUNT {
            return Err(Error::Invalid("layer index"));
        }
        crate::validate_name(&self.name)?;
        if !self.opacity.is_finite() || !(0.0..=1.0).contains(&self.opacity) {
            return Err(Error::Invalid("layer opacity"));
        }
        Ok(())
    }
}

/// Validate full layer lock and alpha-lock rules for a pixel-writing operation targeting `layer`.
/// - Full `layer.locked` blocks all writes (`Error::LayerLocked`).
/// - `layer.lock_alpha` requires `preserve_alpha == true` and `!erase` (`Error::LayerAlphaLocked`).
/// - When `layer.lock_alpha == false`, `preserve_alpha == true` remains allowed so in-flight
///   strokes started under Alpha Lock commit cleanly if a peer toggles it off.
pub fn validate_layer_write_locks(layers: &[WorldLayer; LAYER_COUNT], layer: u8, preserve_alpha: bool, erase: bool) -> Result<()> {
    let meta = layers.get(usize::from(layer)).ok_or(Error::Invalid("layer index"))?;
    if meta.locked {
        return Err(Error::LayerLocked);
    }
    if meta.lock_alpha && (!preserve_alpha || erase) {
        return Err(Error::LayerAlphaLocked);
    }
    Ok(())
}

pub fn default_world_layers() -> [WorldLayer; LAYER_COUNT] {
    std::array::from_fn(|index| WorldLayer {
        id: index as u8,
        name: format!("Layer {}", index + 1),
        opacity: 1.0,
        locked: false,
        blend_mode: LayerBlendMode::Normal,
        lock_alpha: false,
    })
}

pub fn default_layer_order() -> [u8; LAYER_COUNT] {
    [0, 1, 2, 3, 4, 5, 6, 7]
}

pub fn is_default_world_layers(layers: &[WorldLayer; LAYER_COUNT]) -> bool {
    *layers == default_world_layers()
}

pub fn is_default_layer_order(order: &[u8; LAYER_COUNT]) -> bool {
    *order == default_layer_order()
}

pub fn validate_layer_order(order: &[u8; LAYER_COUNT]) -> Result<()> {
    let mut seen = 0_u8;
    for &id in order {
        if usize::from(id) >= LAYER_COUNT {
            return Err(Error::Invalid("layer order"));
        }
        let bit = 1_u8 << id;
        if seen & bit != 0 {
            return Err(Error::Invalid("layer order"));
        }
        seen |= bit;
    }
    if seen != u8::MAX {
        return Err(Error::Invalid("layer order"));
    }
    Ok(())
}

fn default_max_patches() -> usize {
    DEFAULT_MAX_PATCHES
}

fn is_default_max_patches(value: &usize) -> bool {
    *value == DEFAULT_MAX_PATCHES
}

/// Configurable operational bounds, independent of membership count. The hard
/// maxima keep the in-memory reducer bounded; adapters may choose lower limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_operations: usize,
    pub max_strokes: usize,
    pub max_points: usize,
    pub max_tours: usize,
    pub max_media: usize,
    pub max_media_frames: usize,
    #[serde(default = "default_max_patches", skip_serializing_if = "is_default_max_patches")]
    pub max_patches: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_operations: 262_144,
            max_strokes: 65_536,
            max_points: 2_097_152,
            max_tours: 128,
            max_media: 1024,
            max_media_frames: 4096,
            max_patches: DEFAULT_MAX_PATCHES,
        }
    }
}
impl Limits {
    pub fn validate(&self) -> Result<()> {
        if self.max_operations == 0
            || self.max_operations > 1_048_576
            || self.max_strokes == 0
            || self.max_strokes > 262_144
            || self.max_points == 0
            || self.max_points > 8_388_608
            || self.max_tours == 0
            || self.max_tours > 1024
            || self.max_media == 0
            || self.max_media > 4096
            || self.max_media_frames == 0
            || self.max_media_frames > 65_536
            || self.max_patches == 0
            || self.max_patches > MAX_PATCHES_HARD_LIMIT
        {
            return Err(Error::Invalid("reducer limits"));
        }
        Ok(())
    }
}

/// Deterministic rev-0 running chain hash seed for a shared canvas.
pub fn chain_hash_init(canvas: CanvasId, owner: OwnerId, initial_name: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"komaphone-chain-v1:");
    h.update(canvas.as_str().as_bytes());
    h.update([0]);
    h.update(owner.as_str().as_bytes());
    h.update([0]);
    h.update(initial_name.as_bytes());
    format!("{:x}", h.finalize())
}

/// Advance the running canonical event chain hash by one accepted revision.
pub fn chain_hash_step(prev_chain: &str, revision: u64, event_hash: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"komaphone-chain-v1:");
    h.update(prev_chain.as_bytes());
    h.update(revision.to_be_bytes());
    h.update(event_hash.as_bytes());
    format!("{:x}", h.finalize())
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Derived-state snapshot at `revision` WITHOUT duplicating the accepted `events` log.
/// Compressed with `zlib-rs` for immutable pinned checkpoint transfers and fast reopen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldCheckpoint {
    pub schema: u32,
    pub canvas: CanvasId,
    pub owner: OwnerId,
    pub name: String,
    pub initial_name: String,
    pub revision: u64,
    pub metadata_revision: u64,
    pub strokes: BTreeMap<StrokeId, SharedStroke>,
    pub tours: BTreeMap<TourId, Tour>,
    pub media: BTreeMap<MediaId, SharedMedia>,
    #[serde(default = "default_world_layers", skip_serializing_if = "is_default_world_layers")]
    pub layers: [WorldLayer; LAYER_COUNT],
    #[serde(default = "default_layer_order", skip_serializing_if = "is_default_layer_order")]
    pub layer_order: [u8; LAYER_COUNT],
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub layers_revision: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub patches: BTreeMap<PatchId, SharedPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_origin: Option<Box<ImportOrigin>>,
    pub limits: Limits,
    pub points: usize,
    pub media_frames: usize,
    pub sequences: BTreeMap<DeviceId, u64>,
    pub device_authors: BTreeMap<DeviceId, OwnerId>,
    pub tour_revisions: BTreeMap<TourId, u64>,
}

impl WorldCheckpoint {
    pub fn state_hash(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self).map_err(|_| Error::Invalid("checkpoint encoding"))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    /// Encode this checkpoint to canonical JSON + zlib-rs compressed bytes.
    /// Returns `(compressed, compressed_sha256, state_hash, uncompressed_bytes)`.
    pub fn encode_zlib(&self) -> Result<(Vec<u8>, String, String, u64)> {
        use std::io::Write;
        let json = serde_json::to_vec(self).map_err(|_| Error::Invalid("checkpoint encoding"))?;
        let state_hash = format!("{:x}", Sha256::digest(&json));
        let uncompressed = json.len() as u64;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(4));
        enc.write_all(&json).map_err(|_| Error::Invalid("checkpoint compression"))?;
        let compressed = enc.finish().map_err(|_| Error::Invalid("checkpoint compression"))?;
        let compressed_sha256 = format!("{:x}", Sha256::digest(&compressed));
        Ok((compressed, compressed_sha256, state_hash, uncompressed))
    }

    /// Verify compressed hash, stream-decompress under `max_uncompressed` (zip-bomb safe),
    /// verify uncompressed length and `state_hash`, and run full structural/invariant validation.
    pub fn decode_zlib_bounded(
        compressed: &[u8],
        expected_compressed_sha256: &str,
        expected_uncompressed: u64,
        expected_state_hash: &str,
        max_uncompressed: u64,
    ) -> Result<Self> {
        use std::io::Read;
        if expected_uncompressed == 0 || expected_uncompressed > max_uncompressed {
            return Err(Error::Limit("checkpoint uncompressed size"));
        }
        if format!("{:x}", Sha256::digest(compressed)) != expected_compressed_sha256 {
            return Err(Error::Invalid("checkpoint compressed checksum mismatch"));
        }
        let mut decoder = flate2::read::ZlibDecoder::new(compressed).take(max_uncompressed.saturating_add(1));
        let mut json = Vec::with_capacity(usize::try_from(expected_uncompressed.min(8 * 1024 * 1024)).unwrap_or(0));
        decoder.read_to_end(&mut json).map_err(|_| Error::Invalid("checkpoint decompression failed"))?;
        if json.len() as u64 > max_uncompressed || json.len() as u64 != expected_uncompressed {
            return Err(Error::Limit("checkpoint uncompressed length mismatch"));
        }
        if format!("{:x}", Sha256::digest(&json)) != expected_state_hash {
            return Err(Error::Invalid("checkpoint state hash mismatch"));
        }
        let ckpt: Self = serde_json::from_slice(&json).map_err(|_| Error::Invalid("checkpoint payload"))?;
        ckpt.validate()?;
        Ok(ckpt)
    }

    /// Full structural, limits, authorship, stroke, media, patch, layer, tour, and import-origin validation.
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.schema, SHARED_SCHEMA | SHARED_SCHEMA_BRUSH | SHARED_SCHEMA_CREATIVE) {
            return Err(Error::Schema);
        }
        crate::validate_name(&self.name)?;
        crate::validate_name(&self.initial_name)?;
        self.limits.validate()?;
        valid_revision(self.revision)?;
        valid_revision(self.metadata_revision)?;
        valid_revision(self.layers_revision)?;
        for (index, layer) in self.layers.iter().enumerate() {
            layer.validate(index as u8)?;
        }
        validate_layer_order(&self.layer_order)?;
        if self.metadata_revision > self.revision
            || self.layers_revision > self.revision
            || self.revision > self.limits.max_operations as u64
            || self.strokes.len() > self.limits.max_strokes
            || self.points > self.limits.max_points
            || self.tours.len() > self.limits.max_tours
            || self.tour_revisions.len() > self.limits.max_tours
            || self.media.len() > self.limits.max_media
            || self.media_frames > self.limits.max_media_frames
            || self.patches.len() > self.limits.max_patches
        {
            return Err(Error::Limit("checkpoint invariants"));
        }
        if let Some(origin) = &self.import_origin {
            origin.validate(self.canvas, self.owner)?;
        }
        if self.sequences.len() != self.device_authors.len() {
            return Err(Error::Invalid("checkpoint device maps mismatch"));
        }
        for (dev, &seq) in &self.sequences {
            if seq == 0 || seq > i64::MAX as u64 || !self.device_authors.contains_key(dev) {
                return Err(Error::Invalid("checkpoint writer sequence"));
            }
        }
        let mut total_points = 0usize;
        let mut uses_brush = false;
        let mut uses_creative =
            !is_default_world_layers(&self.layers) || !is_default_layer_order(&self.layer_order) || self.layers_revision > 0 || !self.patches.is_empty();
        for (&id, shared) in &self.strokes {
            shared.stroke.validate()?;
            crate::render::spatial_cells(&shared.stroke, crate::MAX_SPATIAL_CELLS)?;
            if shared.stroke.id != id
                || shared.stroke.canvas != self.canvas
                || shared.stroke.revision != 0
                || shared.created_revision == 0
                || shared.created_revision > self.revision
                || shared.changed_revision < shared.created_revision
                || shared.changed_revision > self.revision
                || self.device_authors.get(&shared.device) != Some(&shared.stroke.owner)
            {
                return Err(Error::Invalid("checkpoint stroke invariants"));
            }
            if let Some(prov) = &shared.provenance {
                prov.validate()?;
            }
            if shared.stroke.uses_brush_v2() {
                uses_brush = true;
            }
            if shared.stroke.layer != 0 || shared.stroke.preserve_alpha {
                uses_creative = true;
            }
            total_points = total_points.checked_add(shared.stroke.points.len()).ok_or(Error::Limit("checkpoint points"))?;
        }
        if total_points != self.points || (uses_brush && self.schema < SHARED_SCHEMA_BRUSH) {
            return Err(Error::Invalid("checkpoint stroke point count or schema"));
        }
        let mut total_frames = 0usize;
        for (&id, shared) in &self.media {
            shared.media.validate()?;
            if shared.media.id != id
                || shared.media.canvas != self.canvas
                || shared.created_revision == 0
                || shared.created_revision > self.revision
                || shared.changed_revision < shared.created_revision
                || shared.changed_revision > self.revision
                || self.device_authors.get(&shared.device) != Some(&shared.media.owner)
            {
                return Err(Error::Invalid("checkpoint media invariants"));
            }
            if shared.media.layer != 0 || shared.media.preserve_alpha {
                uses_creative = true;
            }
            total_frames = total_frames.checked_add(shared.media.frames.len()).ok_or(Error::Limit("checkpoint frames"))?;
        }
        if total_frames != self.media_frames {
            return Err(Error::Invalid("checkpoint media frame count"));
        }
        for (&id, shared) in &self.patches {
            shared.patch.validate()?;
            if shared.patch.id != id
                || shared.patch.canvas != self.canvas
                || shared.created_revision == 0
                || shared.created_revision > self.revision
                || shared.changed_revision < shared.created_revision
                || shared.changed_revision > self.revision
                || self.device_authors.get(&shared.device) != Some(&shared.patch.owner)
            {
                return Err(Error::Invalid("checkpoint patch invariants"));
            }
        }
        if uses_creative && self.schema < SHARED_SCHEMA_CREATIVE {
            return Err(Error::Invalid("checkpoint creative schema"));
        }
        for (&id, tour) in &self.tours {
            tour.validate()?;
            if tour.id != id
                || tour.canvas != self.canvas
                || tour.revision == 0
                || tour.revision > self.revision
                || self.tour_revisions.get(&id) != Some(&tour.revision)
            {
                return Err(Error::Invalid("checkpoint tour invariants"));
            }
        }
        for &rev in self.tour_revisions.values() {
            if rev == 0 || rev > self.revision {
                return Err(Error::Invalid("checkpoint tour revision"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    PlaceMedia {
        media: Box<MediaPlacement>,
    },
    SetMediaVisible {
        media: MediaId,
        visible: bool,
    },
    AddStroke {
        stroke: Stroke,
    },
    /// Immutable independent drawing copied through current source authorization.
    CopyStroke {
        stroke: Stroke,
        provenance: Box<StrokeProvenance>,
    },
    /// Undo/redo append visibility changes; immutable stroke bodies survive.
    SetStrokeVisible {
        stroke: StrokeId,
        visible: bool,
    },
    Rename {
        name: String,
        expected_revision: u64,
    },
    PutTour {
        tour: Tour,
        expected_revision: u64,
    },
    RemoveTour {
        tour: TourId,
        expected_revision: u64,
    },
    AddPatch {
        patch: Box<RasterPatch>,
    },
    SetPatchVisible {
        patch: PatchId,
        visible: bool,
    },
    UpdateLayer {
        layer: u8,
        name: String,
        opacity: f32,
        locked: bool,
        #[serde(default, skip_serializing_if = "LayerBlendMode::is_normal")]
        blend_mode: LayerBlendMode,
        #[serde(default, skip_serializing_if = "crate::is_false")]
        lock_alpha: bool,
        expected_revision: u64,
    },
    ReorderLayers {
        order: [u8; LAYER_COUNT],
        expected_revision: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldOp {
    pub id: OpId,
    pub canvas: CanvasId,
    pub author: OwnerId,
    pub device: DeviceId,
    pub sequence: u64,
    pub authority_epoch: u64,
    pub action: Edit,
}
impl WorldOp {
    pub fn required_schema(&self) -> u32 {
        match &self.action {
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                if stroke.layer != 0 || stroke.preserve_alpha {
                    SHARED_SCHEMA_CREATIVE
                } else if stroke.uses_brush_v2() {
                    SHARED_SCHEMA_BRUSH
                } else {
                    SHARED_SCHEMA
                }
            }
            Edit::PlaceMedia { media } => {
                if media.layer != 0 || media.preserve_alpha {
                    SHARED_SCHEMA_CREATIVE
                } else {
                    SHARED_SCHEMA
                }
            }
            Edit::AddPatch { .. } | Edit::SetPatchVisible { .. } | Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } => SHARED_SCHEMA_CREATIVE,
            Edit::SetStrokeVisible { .. } | Edit::SetMediaVisible { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => {
                SHARED_SCHEMA
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.sequence == 0 || self.sequence > i64::MAX as u64 || self.authority_epoch == 0 || self.authority_epoch > i64::MAX as u64 {
            return Err(Error::Invalid("operation sequence or authority epoch"));
        }
        if let Edit::CopyStroke { provenance, .. } = &self.action {
            provenance.validate()?;
        }
        match &self.action {
            Edit::PlaceMedia { media } => {
                media.validate()?;
                if media.canvas != self.canvas || media.owner != self.author {
                    return Err(Error::Invalid("media canvas or owner"));
                }
            }
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                stroke.validate()?;
                // Match the K5 persistence boundary: local values alone do not
                // prove that a stroke/brush footprint stays in the world extent.
                crate::render::spatial_cells(stroke, crate::MAX_SPATIAL_CELLS)?;
                if stroke.canvas != self.canvas || stroke.owner != self.author || stroke.revision != 0 {
                    return Err(Error::Invalid("stroke canvas, author, or uncommitted revision"));
                }
            }
            Edit::Rename { name, expected_revision } => {
                crate::validate_name(name)?;
                valid_revision(*expected_revision)?;
            }
            Edit::PutTour { tour, expected_revision } => {
                tour.validate()?;
                if tour.canvas != self.canvas || tour.revision != 0 {
                    return Err(Error::Invalid("tour canvas or uncommitted revision"));
                }
                valid_revision(*expected_revision)?;
            }
            Edit::RemoveTour { expected_revision, .. } => valid_revision(*expected_revision)?,
            Edit::AddPatch { patch } => {
                patch.validate()?;
                if patch.canvas != self.canvas || patch.owner != self.author {
                    return Err(Error::Invalid("patch canvas or owner"));
                }
            }
            Edit::UpdateLayer { layer, name, opacity, expected_revision, .. } => {
                if usize::from(*layer) >= LAYER_COUNT {
                    return Err(Error::Invalid("layer index"));
                }
                crate::validate_name(name)?;
                if !opacity.is_finite() || !(0.0..=1.0).contains(opacity) {
                    return Err(Error::Invalid("layer opacity"));
                }
                valid_revision(*expected_revision)?;
            }
            Edit::ReorderLayers { order, expected_revision } => {
                validate_layer_order(order)?;
                valid_revision(*expected_revision)?;
            }
            Edit::SetStrokeVisible { .. } | Edit::SetMediaVisible { .. } | Edit::SetPatchVisible { .. } => {}
        }
        Ok(())
    }
}

fn valid_revision(revision: u64) -> Result<()> {
    if revision > i64::MAX as u64 {
        return Err(Error::Limit("revision"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedOp {
    pub revision: u64,
    pub op: WorldOp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedStroke {
    pub stroke: Stroke,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<StrokeProvenance>,
    pub device: DeviceId,
    pub visible: bool,
    pub created_revision: u64,
    pub changed_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Applied,
    Duplicate,
}

/// A bounded canonical checkpoint. Adapters retain accepted events durably and
/// load this reducer outside the frame loop. Viewport renderers use their spatial
/// index, not a serialization/replay of this entire state each frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldState {
    pub schema: u32,
    pub canvas: CanvasId,
    pub owner: OwnerId,
    pub name: String,
    pub revision: u64,
    pub metadata_revision: u64,
    pub strokes: CowMap<StrokeId, SharedStroke>,
    pub tours: CowMap<TourId, Tour>,
    pub media: CowMap<MediaId, SharedMedia>,
    #[serde(default = "default_world_layers", skip_serializing_if = "is_default_world_layers")]
    pub layers: [WorldLayer; LAYER_COUNT],
    #[serde(default = "default_layer_order", skip_serializing_if = "is_default_layer_order")]
    pub layer_order: [u8; LAYER_COUNT],
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub layers_revision: u64,
    #[serde(default, skip_serializing_if = "CowMap::is_empty")]
    pub patches: CowMap<PatchId, SharedPatch>,
    /// Untrusted archive provenance, never live membership or authentication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_origin: Option<Box<ImportOrigin>>,
    initial_name: String,
    limits: Limits,
    points: usize,
    media_frames: usize,
    sequences: BTreeMap<DeviceId, u64>,
    device_authors: BTreeMap<DeviceId, OwnerId>,
    receipts: CowMap<OpId, usize>,
    events: CowEventLog,
    tour_revisions: BTreeMap<TourId, u64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    base_revision: u64,
}
impl WorldState {
    pub fn new(canvas: CanvasId, owner: OwnerId, name: String) -> Result<Self> {
        Self::with_limits(canvas, owner, name, Limits::default())
    }
    pub fn with_limits(canvas: CanvasId, owner: OwnerId, name: String, limits: Limits) -> Result<Self> {
        crate::validate_name(&name)?;
        limits.validate()?;
        Ok(Self {
            schema: SHARED_SCHEMA,
            canvas,
            owner,
            initial_name: name.clone(),
            name,
            revision: 0,
            metadata_revision: 0,
            strokes: CowMap::new(),
            tours: CowMap::new(),
            media: CowMap::new(),
            layers: default_world_layers(),
            layer_order: default_layer_order(),
            layers_revision: 0,
            patches: CowMap::new(),
            import_origin: None,
            limits,
            points: 0,
            media_frames: 0,
            sequences: BTreeMap::new(),
            device_authors: BTreeMap::new(),
            receipts: CowMap::new(),
            events: CowEventLog::new(),
            tour_revisions: BTreeMap::new(),
            base_revision: 0,
        })
    }
    pub fn from_checkpoint(ckpt: WorldCheckpoint) -> Result<Self> {
        ckpt.validate()?;
        Ok(Self {
            schema: ckpt.schema,
            canvas: ckpt.canvas,
            owner: ckpt.owner,
            name: ckpt.name,
            initial_name: ckpt.initial_name,
            revision: ckpt.revision,
            metadata_revision: ckpt.metadata_revision,
            strokes: CowMap::from_btree_map(ckpt.strokes),
            tours: CowMap::from_btree_map(ckpt.tours),
            media: CowMap::from_btree_map(ckpt.media),
            layers: ckpt.layers,
            layer_order: ckpt.layer_order,
            layers_revision: ckpt.layers_revision,
            patches: CowMap::from_btree_map(ckpt.patches),
            import_origin: ckpt.import_origin,
            limits: ckpt.limits,
            points: ckpt.points,
            media_frames: ckpt.media_frames,
            sequences: ckpt.sequences,
            device_authors: ckpt.device_authors,
            receipts: CowMap::new(),
            events: CowEventLog::new(),
            tour_revisions: ckpt.tour_revisions,
            base_revision: ckpt.revision,
        })
    }
    pub fn to_checkpoint(&self) -> WorldCheckpoint {
        WorldCheckpoint {
            schema: self.schema,
            canvas: self.canvas,
            owner: self.owner,
            name: self.name.clone(),
            initial_name: self.initial_name.clone(),
            revision: self.revision,
            metadata_revision: self.metadata_revision,
            strokes: self.strokes.to_btree_map(),
            tours: self.tours.to_btree_map(),
            media: self.media.to_btree_map(),
            layers: self.layers.clone(),
            layer_order: self.layer_order,
            layers_revision: self.layers_revision,
            patches: self.patches.to_btree_map(),
            import_origin: self.import_origin.clone(),
            limits: self.limits,
            points: self.points,
            media_frames: self.media_frames,
            sequences: self.sequences.clone(),
            device_authors: self.device_authors.clone(),
            tour_revisions: self.tour_revisions.clone(),
        }
    }
    pub fn initial_name(&self) -> &str {
        &self.initial_name
    }
    pub fn base_revision(&self) -> u64 {
        self.base_revision
    }
    pub fn has_full_history(&self) -> bool {
        self.base_revision == 0
    }
    pub fn device_author(&self, device: DeviceId) -> Option<OwnerId> {
        self.device_authors.get(&device).copied()
    }
    pub fn media_frame_count(&self) -> usize {
        self.media_frames
    }
    pub fn tour_count(&self) -> usize {
        self.tour_revisions.len()
    }
    pub fn limits(&self) -> Limits {
        self.limits
    }
    pub fn point_count(&self) -> usize {
        self.points
    }
    pub fn operation_count(&self) -> usize {
        (self.base_revision as usize).saturating_add(self.events.len())
    }
    pub fn next_sequence(&self, device: DeviceId) -> Result<u64> {
        self.sequences.get(&device).copied().unwrap_or(0).checked_add(1).filter(|n| *n <= i64::MAX as u64).ok_or(Error::Limit("writer sequence"))
    }
    pub fn receipt(&self, id: OpId) -> Option<&AcceptedOp> {
        self.receipts.get(&id).and_then(|index| self.events.get(*index))
    }
    pub fn tour_revision(&self, id: TourId) -> u64 {
        self.tour_revisions.get(&id).copied().unwrap_or(0)
    }
    pub fn events_after(&self, after: u64, limit: usize) -> Result<&[AcceptedOp]> {
        if after > self.revision || after < self.base_revision || limit == 0 || limit > MAX_EVENT_PAGE {
            return Err(Error::Invalid("event page"));
        }
        let start = usize::try_from(after - self.base_revision).map_err(|_| Error::Limit("event offset"))?;
        self.events.slice_from(start, limit).ok_or(Error::Invalid("event range"))
    }
    /// Returns the retained accepted operation at exact `revision`, or `None` if
    /// `revision` is out of bounds or predates `base_revision`.
    pub fn event_at(&self, revision: u64) -> Option<&AcceptedOp> {
        if revision <= self.base_revision || revision > self.revision {
            return None;
        }
        let offset = revision.checked_sub(self.base_revision)?.checked_sub(1)?;
        let index = usize::try_from(offset).ok()?;
        self.events.get(index)
    }
    /// Returns a zero-allocation `ExactSizeIterator` over up to `limit` retained
    /// accepted operations strictly after `after`, crossing internal COW chunk and
    /// fork-sealed boundaries seamlessly.
    pub fn iter_events_after(&self, after: u64, limit: usize) -> Result<EventRangeIter<'_>> {
        if after > self.revision || after < self.base_revision {
            return Err(Error::Invalid("event page"));
        }
        let start = usize::try_from(after - self.base_revision).map_err(|_| Error::Limit("event offset"))?;
        let end = start.saturating_add(limit).min(self.events.len());
        self.events.iter_range(start, end).ok_or(Error::Invalid("event range"))
    }
    /// Pure read-only count of accepted revisions strictly after `reviewed_revision` without
    /// allocating or clamping to `MAX_EVENT_PAGE`, and without mutating `reviewed_revision`.
    /// When `include_own` is `false`, excludes retained events authored by `viewer` and bounds
    /// any pre-checkpoint gap (`effective_base.saturating_sub(reviewed_revision)`) by the total
    /// non-viewer pre-checkpoint operations recorded in `sequences`/`device_authors`.
    pub fn unseen_change_count(&self, reviewed_revision: u64, viewer: OwnerId, include_own: bool) -> u64 {
        if reviewed_revision >= self.revision {
            return 0;
        }
        if include_own {
            return self.revision.saturating_sub(reviewed_revision);
        }
        let effective_base = self.base_revision.max(self.revision.saturating_sub(self.events.len() as u64));
        let pre_gap = effective_base.saturating_sub(reviewed_revision);
        let pre_checkpoint = if pre_gap == 0 {
            0
        } else {
            let total_seq = self.sequences.values().fold(0u64, |acc, &seq| acc.saturating_add(seq));
            if total_seq == self.revision {
                let total_other =
                    self.sequences.iter().filter(|(dev, _)| self.device_authors.get(dev) != Some(&viewer)).fold(0u64, |acc, (_, &seq)| acc.saturating_add(seq));
                let post_other = self.events.iter().filter(|event| event.op.author != viewer).count() as u64;
                let pre_other = total_other.saturating_sub(post_other);
                pre_gap.min(pre_other)
            } else {
                pre_gap
            }
        };
        let scan_after = reviewed_revision.max(effective_base);
        let start = usize::try_from(scan_after.saturating_sub(self.base_revision)).unwrap_or(self.events.len());
        let retained = self.events.iter_range(start, self.events.len()).into_iter().flatten().filter(|event| event.op.author != viewer).count() as u64;
        pre_checkpoint.saturating_add(retained)
    }
    pub fn is_layer_locked(&self, layer: u8) -> Result<bool> {
        self.layers.get(usize::from(layer)).map(|item| item.locked).ok_or(Error::Invalid("layer index"))
    }
    pub fn is_layer_alpha_locked(&self, layer: u8) -> Result<bool> {
        self.layers.get(usize::from(layer)).map(|item| item.lock_alpha).ok_or(Error::Invalid("layer index"))
    }
    pub fn validate_layer_write(&self, layer: u8, preserve_alpha: bool, erase: bool) -> Result<()> {
        validate_layer_write_locks(&self.layers, layer, preserve_alpha, erase)
    }
    pub fn apply(&mut self, accepted: &AcceptedOp) -> Result<Applied> {
        if !matches!(self.schema, SHARED_SCHEMA | SHARED_SCHEMA_BRUSH | SHARED_SCHEMA_CREATIVE) {
            return Err(Error::Schema);
        }
        accepted.op.validate()?;
        valid_revision(accepted.revision)?;
        if let Some(previous) = self.receipt(accepted.op.id) {
            return if previous == accepted { Ok(Applied::Duplicate) } else { Err(Error::DuplicateMismatch) };
        }
        let op = &accepted.op;
        if op.canvas != self.canvas {
            return Err(Error::Invalid("operation canvas"));
        }
        let expected = self.revision.checked_add(1).ok_or(Error::Limit("revision"))?;
        if accepted.revision != expected {
            return Err(Error::Revision { expected });
        }
        if let Some(origin) = &self.import_origin {
            if accepted.revision <= origin.source_revision {
                if !origin.imported_device(op.device) || !origin.actors.iter().any(|actor| actor.imported == op.author) {
                    return Err(Error::Invalid("imported history writer"));
                }
            } else if origin.imported_device(op.device) {
                return Err(Error::Permission);
            }
        }
        let expected = self.next_sequence(op.device)?;
        if op.sequence != expected {
            return Err(Error::Sequence { expected });
        }
        if self.device_authors.get(&op.device).is_some_and(|author| *author != op.author) {
            return Err(Error::Permission);
        }
        if self.operation_count() >= self.limits.max_operations {
            return Err(Error::Limit("retained operation history"));
        }
        // Validate the complete candidate before changing any field.
        match &op.action {
            Edit::PlaceMedia { media } => {
                if self.media.contains_key(&media.id) {
                    return Err(Error::DuplicateMismatch);
                }
                self.validate_layer_write(media.layer, media.preserve_alpha, false)?;
                if self.media.len() >= self.limits.max_media || self.media_frames.saturating_add(media.frames.len()) > self.limits.max_media_frames {
                    return Err(Error::Limit("retained media or frames"));
                }
            }
            Edit::SetMediaVisible { media, .. } => {
                let existing = self.media.get(media).ok_or(Error::Invalid("missing media"))?;
                if existing.device != op.device || existing.media.owner != op.author {
                    return Err(Error::Permission);
                }
                if self.is_layer_locked(existing.media.layer)? {
                    return Err(Error::LayerLocked);
                }
            }
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                if self.strokes.contains_key(&stroke.id) {
                    return Err(Error::DuplicateMismatch);
                }
                self.validate_layer_write(stroke.layer, stroke.preserve_alpha, stroke.erase)?;
                if self.strokes.len() >= self.limits.max_strokes {
                    return Err(Error::Limit("stroke count"));
                }
                if self.points.saturating_add(stroke.points.len()) > self.limits.max_points {
                    return Err(Error::Limit("retained stroke points"));
                }
            }
            Edit::SetStrokeVisible { stroke, .. } => {
                let existing = self.strokes.get(stroke).ok_or(Error::Invalid("missing stroke"))?;
                if existing.device != op.device || existing.stroke.owner != op.author {
                    return Err(Error::Permission);
                }
                if self.is_layer_locked(existing.stroke.layer)? {
                    return Err(Error::LayerLocked);
                }
            }
            Edit::AddPatch { patch } => {
                if self.patches.contains_key(&patch.id) {
                    return Err(Error::DuplicateMismatch);
                }
                self.validate_layer_write(patch.layer, patch.preserve_alpha, false)?;
                if self.patches.len() >= self.limits.max_patches {
                    return Err(Error::Limit("patch count"));
                }
            }
            Edit::SetPatchVisible { patch, .. } => {
                let existing = self.patches.get(patch).ok_or(Error::Invalid("missing patch"))?;
                if existing.device != op.device || existing.patch.owner != op.author {
                    return Err(Error::Permission);
                }
                if self.is_layer_locked(existing.patch.layer)? {
                    return Err(Error::LayerLocked);
                }
            }
            Edit::UpdateLayer { expected_revision, .. } | Edit::ReorderLayers { expected_revision, .. } => {
                if *expected_revision != self.layers_revision {
                    return Err(Error::Conflict { current: self.layers_revision });
                }
            }
            Edit::Rename { expected_revision, .. } => {
                let historical = self.import_origin.as_ref().filter(|origin| accepted.revision <= origin.source_revision);
                let permitted =
                    historical.map_or(op.author == self.owner, |origin| origin.actors.iter().any(|actor| actor.imported == op.author && actor.can_rename));
                if !permitted {
                    return Err(Error::Permission);
                }
                if *expected_revision != self.metadata_revision {
                    return Err(Error::Conflict { current: self.metadata_revision });
                }
            }
            Edit::PutTour { tour, expected_revision } => {
                let current = self.tour_revision(tour.id);
                if *expected_revision != current {
                    return Err(Error::Conflict { current });
                }
                if !self.tour_revisions.contains_key(&tour.id) && self.tour_revisions.len() >= self.limits.max_tours {
                    return Err(Error::Limit("tour identities"));
                }
            }
            Edit::RemoveTour { tour, expected_revision } => {
                let current = self.tour_revision(*tour);
                if *expected_revision != current {
                    return Err(Error::Conflict { current });
                }
                if !self.tours.contains_key(tour) {
                    return Err(Error::Invalid("missing tour"));
                }
            }
        }
        self.schema = self.schema.max(op.required_schema());
        match &op.action {
            Edit::PlaceMedia { media } => {
                self.media_frames += media.frames.len();
                self.media.insert(
                    media.id,
                    SharedMedia {
                        media: *media.clone(),
                        device: op.device,
                        visible: true,
                        created_revision: accepted.revision,
                        changed_revision: accepted.revision,
                    },
                );
            }
            Edit::SetMediaVisible { media, visible } => {
                let existing = self.media.get_mut(media).ok_or(Error::Invalid("missing media"))?;
                existing.visible = *visible;
                existing.changed_revision = accepted.revision;
            }
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                self.points += stroke.points.len();
                self.strokes.insert(
                    stroke.id,
                    SharedStroke {
                        stroke: stroke.clone(),
                        provenance: match &op.action {
                            Edit::CopyStroke { provenance, .. } => Some(*provenance.clone()),
                            _ => None,
                        },
                        device: op.device,
                        visible: true,
                        created_revision: accepted.revision,
                        changed_revision: accepted.revision,
                    },
                );
            }
            Edit::SetStrokeVisible { stroke, visible } => {
                // Presence was checked before mutation. A missing item here would
                // mean corrupt state; return an error instead of indexing/panicking.
                let existing = self.strokes.get_mut(stroke).ok_or(Error::Invalid("missing stroke"))?;
                existing.visible = *visible;
                existing.changed_revision = accepted.revision;
            }
            Edit::AddPatch { patch } => {
                self.patches.insert(
                    patch.id,
                    SharedPatch {
                        patch: *patch.clone(),
                        device: op.device,
                        visible: true,
                        created_revision: accepted.revision,
                        changed_revision: accepted.revision,
                    },
                );
            }
            Edit::SetPatchVisible { patch, visible } => {
                let existing = self.patches.get_mut(patch).ok_or(Error::Invalid("missing patch"))?;
                existing.visible = *visible;
                existing.changed_revision = accepted.revision;
            }
            Edit::UpdateLayer { layer, name, opacity, locked, blend_mode, lock_alpha, .. } => {
                let slot = self.layers.get_mut(usize::from(*layer)).ok_or(Error::Invalid("layer index"))?;
                *slot = WorldLayer { id: *layer, name: name.clone(), opacity: *opacity, locked: *locked, blend_mode: *blend_mode, lock_alpha: *lock_alpha };
                self.layers_revision = accepted.revision;
            }
            Edit::ReorderLayers { order, .. } => {
                self.layer_order = *order;
                self.layers_revision = accepted.revision;
            }
            Edit::Rename { name, .. } => {
                self.name = name.clone();
                self.metadata_revision = accepted.revision;
            }
            Edit::PutTour { tour, .. } => {
                let mut committed = tour.clone();
                committed.revision = accepted.revision;
                self.tours.insert(tour.id, committed);
                self.tour_revisions.insert(tour.id, accepted.revision);
            }
            Edit::RemoveTour { tour, .. } => {
                self.tours.remove(tour);
                self.tour_revisions.insert(*tour, accepted.revision);
            }
        }
        self.revision = accepted.revision;
        self.sequences.insert(op.device, op.sequence);
        self.device_authors.insert(op.device, op.author);
        self.receipts.insert(op.id, self.events.len());
        self.events.push(accepted.clone());
        Ok(Applied::Applied)
    }
    /// Validate untrusted/deserialized checkpoints once at the storage boundary.
    /// Transport adapters must additionally cap encoded/decompressed input bytes.
    pub fn validate(&self) -> Result<()> {
        if !matches!(self.schema, SHARED_SCHEMA | SHARED_SCHEMA_BRUSH | SHARED_SCHEMA_CREATIVE) {
            return Err(Error::Schema);
        }
        self.limits.validate()?;
        if self.events.len() > self.limits.max_operations
            || self.strokes.len() > self.limits.max_strokes
            || self.points > self.limits.max_points
            || self.tour_revisions.len() > self.limits.max_tours
            || self.media.len() > self.limits.max_media
            || self.media_frames > self.limits.max_media_frames
            || self.patches.len() > self.limits.max_patches
        {
            return Err(Error::Limit("checkpoint"));
        }
        if let Some(origin) = &self.import_origin {
            origin.validate(self.canvas, self.owner)?;
        }
        if self.base_revision > 0 {
            if self.base_revision.saturating_add(self.events.len() as u64) != self.revision {
                return Err(Error::Invalid("checkpoint base revision mismatch"));
            }
            self.to_checkpoint().validate()?;
            for (idx, event) in self.events.iter().enumerate() {
                if event.revision != self.base_revision.saturating_add(idx as u64 + 1)
                    || event.op.canvas != self.canvas
                    || self.receipts.get(&event.op.id) != Some(&idx)
                {
                    return Err(Error::Invalid("checkpoint tail event mismatch"));
                }
                event.op.validate()?;
            }
            return Ok(());
        }
        let mut rebuilt = Self::with_limits(self.canvas, self.owner, self.initial_name.clone(), self.limits)?;
        rebuilt.import_origin = self.import_origin.clone();
        for event in &self.events {
            rebuilt.apply(event)?;
        }
        if rebuilt != *self {
            return Err(Error::Invalid("checkpoint differs from accepted history"));
        }
        self.validate_imported_prefix()?;
        Ok(())
    }
    /// Replay every causal event even when the review UI filters authors.
    pub fn replay_to(&self, revision: u64) -> Result<Self> {
        if revision > self.revision {
            return Err(Error::Invalid("future replay revision"));
        }
        let mut result = Self::with_limits(self.canvas, self.owner, self.initial_name.clone(), self.limits)?;
        result.import_origin = self.import_origin.clone();
        if revision == 0 {
            return Ok(result);
        }
        if self.base_revision > 0 {
            return Err(Error::Invalid("full history before checkpoint must be fetched before historical replay"));
        }
        let count = usize::try_from(revision).map_err(|_| Error::Limit("replay revision"))?;
        for event in self.events.iter_range(0, count).ok_or(Error::Invalid("replay history gap"))? {
            result.apply(event)?;
        }
        Ok(result)
    }
    /// Canonical checkpoint hash, independent of map insertion order and clocks.
    /// Compute on accepted changes/export, never on every paint frame.
    pub fn canonical_hash(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self).map_err(|_| Error::Invalid("checkpoint serialization"))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    /// Copy accepted history into a fresh canvas namespace. This is pure data
    /// conversion, never proof of ownership or permission to publish the copy.
    /// Historical writer IDs and source provenance retain their original meaning.
    pub fn copy_to(&self, canvas: CanvasId) -> Result<Self> {
        self.validate()?;
        if canvas == self.canvas {
            return Err(Error::Invalid("copy requires a new canvas identity"));
        }
        if self.import_origin.as_ref().is_some_and(|origin| self.revision < origin.source_revision) {
            return Err(Error::Invalid("copy requires the complete imported history prefix; partial replay is read-only"));
        }
        let mut result = Self::with_limits(canvas, self.owner, self.initial_name.clone(), self.limits)?;
        result.import_origin = self.import_origin.clone();
        for original in &self.events {
            let mut event = original.clone();
            event.op.canvas = canvas;
            match &mut event.op.action {
                Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => stroke.canvas = canvas,
                Edit::PlaceMedia { media } => media.canvas = canvas,
                Edit::AddPatch { patch } => patch.canvas = canvas,
                Edit::PutTour { tour, .. } => {
                    tour.canvas = canvas;
                    for stop in &mut tour.stops {
                        stop.camera.canvas = canvas;
                    }
                }
                _ => {}
            }
            result.apply(&event)?;
        }
        result.refresh_imported_prefix_hash()?;
        Ok(result)
    }
    pub fn change(&self, event: &AcceptedOp) -> Result<Change> {
        if event.op.canvas != self.canvas || self.receipt(event.op.id) != Some(event) {
            return Err(Error::Invalid("unaccepted change"));
        }
        let region: Option<RegionKey> = match &event.op.action {
            Edit::PlaceMedia { media } => Some(media.anchor),
            Edit::SetMediaVisible { media, .. } => self.media.get(media).map(|value| value.media.anchor),
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => Some(stroke.anchor),
            Edit::SetStrokeVisible { stroke, .. } => self.strokes.get(stroke).map(|value| value.stroke.anchor),
            Edit::AddPatch { patch } => Some(patch.anchor),
            Edit::SetPatchVisible { patch, .. } => self.patches.get(patch).map(|value| value.patch.anchor),
            Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => None,
        };
        Ok(Change { revision: event.revision, author: event.op.author, device: event.op.device, region })
    }
}

#[cfg(test)]
mod unseen_change_count_tests {
    use super::*;
    use crate::{RegionKey, Srgba, Stroke, StrokeId};

    fn id32(n: u8) -> String {
        format!("{n:032x}")
    }

    fn stroke_op(canvas: CanvasId, author: OwnerId, device: DeviceId, seq: u64, rev: u64, op_n: u8, stroke_n: u8) -> AcceptedOp {
        let stroke = Stroke {
            id: StrokeId::new(&id32(stroke_n)).unwrap(),
            canvas,
            owner: author,
            revision: 0,
            layer: 0,
            anchor: RegionKey::default(),
            width: 4.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            points: vec![[0.0, 0.0], [10.0, 10.0]],
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        AcceptedOp {
            revision: rev,
            op: WorldOp { id: OpId::new(&id32(op_n)).unwrap(), canvas, author, device, sequence: seq, authority_epoch: 1, action: Edit::AddStroke { stroke } },
        }
    }

    fn undo_op(canvas: CanvasId, author: OwnerId, device: DeviceId, seq: u64, rev: u64, op_n: u8, stroke_n: u8) -> AcceptedOp {
        AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&id32(op_n)).unwrap(),
                canvas,
                author,
                device,
                sequence: seq,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: StrokeId::new(&id32(stroke_n)).unwrap(), visible: false },
            },
        }
    }

    #[test]
    fn unseen_change_count_excludes_own_strokes_and_undos_and_preserves_pre_checkpoint_gap() {
        let canvas = CanvasId::new(&id32(1)).unwrap();
        let me = OwnerId::new(&id32(2)).unwrap();
        let peer = OwnerId::new(&id32(3)).unwrap();
        let my_dev = DeviceId::new(&id32(4)).unwrap();
        let peer_dev = DeviceId::new(&id32(5)).unwrap();

        let mut world = WorldState::new(canvas, me, "CatchUp".into()).unwrap();
        // Local stroke + local undo: 0 new for `me` when include_own == false, 2 when true.
        world.apply(&stroke_op(canvas, me, my_dev, 1, 1, 10, 10)).unwrap();
        world.apply(&undo_op(canvas, me, my_dev, 2, 2, 11, 10)).unwrap();
        assert_eq!(world.unseen_change_count(0, me, false), 0, "local stroke + local undo must yield 0 new");
        assert_eq!(world.unseen_change_count(0, me, true), 2, "include_own=true must count local changes");
        assert_eq!(world.unseen_change_count(0, peer, false), 2, "peer must see both changes from `me`");

        // Remote strokes increment +1 each.
        world.apply(&stroke_op(canvas, peer, peer_dev, 1, 3, 12, 12)).unwrap();
        assert_eq!(world.unseen_change_count(0, me, false), 1);
        world.apply(&stroke_op(canvas, peer, peer_dev, 2, 4, 13, 13)).unwrap();
        assert_eq!(world.unseen_change_count(0, me, false), 2);
        assert_eq!(world.unseen_change_count(0, me, true), 4);
        assert_eq!(world.unseen_change_count(3, me, false), 1);
        assert_eq!(world.unseen_change_count(4, me, false), 0);

        // Pre-checkpoint gap preserved when world is loaded from a checkpoint at revision 4.
        let mut from_ckpt = WorldState::from_checkpoint(world.to_checkpoint()).unwrap();
        assert_eq!(from_ckpt.base_revision(), 4);
        // Apply 1 local edit (rev 5) and 1 remote edit (rev 6) after checkpoint.
        from_ckpt.apply(&stroke_op(canvas, me, my_dev, 3, 5, 14, 14)).unwrap();
        from_ckpt.apply(&stroke_op(canvas, peer, peer_dev, 3, 6, 15, 15)).unwrap();
        // reviewed_revision = 1 -> pre-checkpoint gap is 3 (revs 2..=4), clamped by pre_other = 2
        // (only revs 3 and 4 are remote; rev 2 was own undo) + 1 remote post-checkpoint (rev 6) = 3.
        assert_eq!(from_ckpt.unseen_change_count(1, me, false), 3);
        assert_eq!(from_ckpt.unseen_change_count(1, me, true), 5);
        // reviewed_revision = 3 -> pre-checkpoint gap is 1 (rev 4), clamped by pre_other = 2 -> 1 + 1 = 2.
        assert_eq!(from_ckpt.unseen_change_count(3, me, false), 2);
        // reviewed_revision = 4 -> 0 pre-checkpoint gap + 1 remote post-checkpoint = 1.
        assert_eq!(from_ckpt.unseen_change_count(4, me, false), 1);
        assert_eq!(from_ckpt.unseen_change_count(4, me, true), 2);
    }

    #[test]
    fn wscf01_solo_checkpoint_yields_zero_unseen_changes_for_author() {
        let canvas = CanvasId::new(&id32(0x21)).unwrap();
        let me = OwnerId::new(&id32(0x22)).unwrap();
        let peer = OwnerId::new(&id32(0x23)).unwrap();
        let my_dev = DeviceId::new(&id32(0x24)).unwrap();

        let mut world = WorldState::new(canvas, me, "SoloCheckpoint".into()).unwrap();
        let count = 1024u64;
        for rev in 1..=count {
            let op_id = OpId::new(&format!("{rev:032x}")).unwrap();
            let stroke_id = StrokeId::new(&format!("{:032x}", rev + 10_000)).unwrap();
            let stroke = Stroke {
                id: stroke_id,
                canvas,
                owner: me,
                revision: 0,
                layer: 0,
                anchor: RegionKey::default(),
                width: 4.0,
                color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                erase: false,
                points: vec![[0.0, 0.0], [10.0, 10.0]],
                brush: None,
                samples: None,
                preserve_alpha: false,
            };
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp { id: op_id, canvas, author: me, device: my_dev, sequence: rev, authority_epoch: 1, action: Edit::AddStroke { stroke } },
                })
                .unwrap();
        }
        let mut from_ckpt = WorldState::from_checkpoint(world.to_checkpoint()).unwrap();
        assert_eq!(from_ckpt.base_revision(), count);
        assert_eq!(from_ckpt.unseen_change_count(0, me, false), 0, "solo checkpoint must yield 0 new for author");
        assert_eq!(from_ckpt.unseen_change_count(500, me, false), 0, "partial solo reviewed_revision must yield 0 new");
        assert_eq!(from_ckpt.unseen_change_count(0, me, true), count, "include_own=true must still return full revision count");
        assert_eq!(from_ckpt.unseen_change_count(0, peer, false), count, "peer must see all 1024 author ops");

        // Additional own op after checkpoint must still yield 0 new for author.
        let next_rev = count + 1;
        from_ckpt.apply(&stroke_op(canvas, me, my_dev, next_rev, next_rev, 0xfe, 0xfe)).unwrap();
        assert_eq!(from_ckpt.unseen_change_count(0, me, false), 0, "post-checkpoint own edit must keep 0 new");
        assert_eq!(from_ckpt.unseen_change_count(0, me, true), next_rev);
    }
}
