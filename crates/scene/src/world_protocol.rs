//! Bounded canvas protocol. Identity is derived from authenticated transport, never this payload.
use serde::{Deserialize, Serialize};

use crate::shared::media::{AssetHash, MediaFrame, Provenance};
use crate::shared::{AcceptedOp, DeviceId, MediaId, OpId, SourceId, WorldOp};
use crate::{Camera, CanvasId, OwnerId, Point, RegionKey, Srgba, StrokeId};

pub const VERSION: u16 = 8;
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_APPEND_BATCH: usize = 64;
pub const MAX_APPEND_BATCH_BYTES: usize = 512 * 1024;
pub const MAX_PAGE: u32 = 128;
pub const MAX_PREVIEW_POINTS: usize = 128;
pub const MAX_PREF_BOOKMARKS: usize = 128;
pub const MAX_PREF_BOOKMARKS_BYTES: usize = 32 * 1024;
pub const SHORT_INVITE_ALPHABET: &[u8; 30] = b"23456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const SHORT_INVITE_LEN: usize = 8;
pub const MAX_INVITE_CODE_OR_TOKEN_BYTES: usize = 512;
pub type PrefBookmark = crate::Bookmark;
/// Default and hard per-chunk wire cap for media transfers (`32 KiB` raw).
pub const MAX_MEDIA_CHUNK_BYTES: usize = 32 * 1024;
/// Hard per-frame wire cap for WebSocket control/presence frames (`64 KiB`).
pub const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
pub const MAX_WS_PEERS: usize = 128;
pub const MAX_WS_REASON_BYTES: usize = 256;
pub type RoomId = SourceId;
/// Default chunk size for pinned checkpoint transfers (`256 KiB` raw -> well inside `MAX_RESPONSE_BYTES`).
pub const CHECKPOINT_CHUNK_BYTES: u32 = 262_144;
/// Hard per-chunk wire cap for checkpoint transfers (`1 MiB`).
pub const MAX_CHECKPOINT_CHUNK_BYTES: u32 = 1024 * 1024;
/// Hard compressed checkpoint blob bound (`32 MiB`).
pub const MAX_CHECKPOINT_COMPRESSED_BYTES: u64 = 32 * 1024 * 1024;
/// Hard uncompressed checkpoint JSON bound enforced during streaming decompression (`128 MiB`).
pub const MAX_CHECKPOINT_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub version: u16,
    pub action: Action,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Identity {},
    Create {
        canvas: CanvasId,
        name: String,
    },
    /// Restore an independently owned copy of a verified accepted source prefix.
    /// The authority must require current source ownership; archive IDs are data.
    RestoreCopy {
        source_canvas: CanvasId,
        source_revision: u64,
        source_hash: AssetHash,
        new_canvas: CanvasId,
    },
    /// Staging is bound to the authenticated importer/device, never archive IDs.
    ImportBegin {
        id: OpId,
        new_canvas: CanvasId,
        manifest_sha256: AssetHash,
        manifest_bytes: u64,
        total_bytes: u64,
    },
    ImportChunk {
        id: OpId,
        object: ImportObject,
        offset: u64,
        #[serde(with = "serde_import_b64")]
        bytes: Vec<u8>,
    },
    ImportCommit {
        id: OpId,
    },
    ImportCancel {
        id: OpId,
    },
    List {
        after: Option<CanvasId>,
        limit: u32,
    },
    /// Only the authenticated owner's recoverable deleted canvases.
    Trash {
        after: Option<CanvasId>,
        limit: u32,
    },
    Delete {
        canvas: CanvasId,
        expected_epoch: u64,
    },
    RestoreOriginal {
        canvas: CanvasId,
        expected_epoch: u64,
    },
    Info {
        canvas: CanvasId,
    },
    Members {
        canvas: CanvasId,
        after: Option<OwnerId>,
        limit: u32,
    },
    People {
        after: Option<OwnerId>,
        limit: u32,
    },
    PrepareGameMedia {
        canvas: CanvasId,
        source: GameMediaSource,
    },
    RemixGame {
        operation: WorldOp,
        room: SourceId,
    },
    RemixCanvas {
        operation: WorldOp,
        source_canvas: CanvasId,
        source_media: MediaId,
    },
    RemixStroke {
        operation: WorldOp,
    },
    FetchMedia {
        canvas: CanvasId,
        hash: AssetHash,
        offset: u64,
    },
    UploadPatchChunk {
        canvas: CanvasId,
        hash: AssetHash,
        total_bytes: u64,
        offset: u64,
        #[serde(with = "serde_import_b64")]
        bytes: Vec<u8>,
    },
    Invite {
        canvas: CanvasId,
        id: OpId,
        recipient: OwnerId,
        secret: String,
        expires_at_ms: u64,
    },
    CancelInvite {
        canvas: CanvasId,
        id: OpId,
    },
    PreviewInvite {
        code_or_token: String,
    },
    Accept {
        canvas: CanvasId,
        id: OpId,
        secret: String,
    },
    AcceptCode {
        code_or_token: String,
    },
    GetPrefs {
        canvas: CanvasId,
    },
    PutPrefs {
        canvas: CanvasId,
        reviewed_revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bookmarks: Option<Vec<PrefBookmark>>,
        #[serde(default)]
        bookmarks_updated_ms: u64,
    },
    Remove {
        canvas: CanvasId,
        member: OwnerId,
    },
    Leave {
        canvas: CanvasId,
    },
    Append {
        operation: WorldOp,
    },
    AppendBatch {
        operations: Vec<WorldOp>,
    },
    Events {
        canvas: CanvasId,
        after: u64,
        through: Option<u64>,
        limit: u32,
    },
    /// Inspect the latest pinned immutable derived checkpoint for a canvas (if any).
    CheckpointMeta {
        canvas: CanvasId,
    },
    /// Fetch a byte range from a checkpoint pinned to its exact immutable `(revision, compressed_sha256)`.
    CheckpointChunk {
        canvas: CanvasId,
        revision: u64,
        compressed_sha256: AssetHash,
        offset: u64,
        len: u32,
    },
    Presence {
        canvas: CanvasId,
        epoch: u64,
        camera: Camera,
        preview: Vec<[f64; 2]>,
        #[serde(default)]
        cursor: Option<Point>,
        #[serde(default)]
        stroke: Option<PreviewStyle>,
        #[serde(default, skip_serializing_if = "crate::is_zero_u8")]
        active_layer: u8,
    },
    Peers {
        canvas: CanvasId,
    },
    /// Negotiate a transient device-scoped presence stream. A nonce only identifies a retry.
    PresenceOpen {
        canvas: CanvasId,
        epoch: u64,
        nonce: OpId,
    },
    /// Publish the latest sample; the authority ignores serials already superseded.
    PresenceUpdate {
        canvas: CanvasId,
        epoch: u64,
        stream: OpId,
        serial: u64,
        camera: Camera,
        preview: Vec<[f64; 2]>,
        #[serde(default)]
        cursor: Option<Point>,
        #[serde(default)]
        stroke: Option<PreviewStyle>,
        #[serde(default, skip_serializing_if = "crate::is_zero_u8")]
        active_layer: u8,
    },
    PresenceRead {
        canvas: CanvasId,
        stream: OpId,
    },
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Identity {} => f.debug_struct("Identity").finish(),
            Self::Create { canvas, name } => f.debug_struct("Create").field("canvas", canvas).field("name", name).finish(),
            Self::RestoreCopy { source_canvas, source_revision, source_hash, new_canvas } => f
                .debug_struct("RestoreCopy")
                .field("source_canvas", source_canvas)
                .field("source_revision", source_revision)
                .field("source_hash", source_hash)
                .field("new_canvas", new_canvas)
                .finish(),
            Self::ImportBegin { id, new_canvas, manifest_sha256, manifest_bytes, total_bytes } => f
                .debug_struct("ImportBegin")
                .field("id", id)
                .field("new_canvas", new_canvas)
                .field("manifest_sha256", manifest_sha256)
                .field("manifest_bytes", manifest_bytes)
                .field("total_bytes", total_bytes)
                .finish(),
            Self::ImportChunk { id, object, offset, bytes } => {
                f.debug_struct("ImportChunk").field("id", id).field("object", object).field("offset", offset).field("bytes", bytes).finish()
            }
            Self::ImportCommit { id } => f.debug_struct("ImportCommit").field("id", id).finish(),
            Self::ImportCancel { id } => f.debug_struct("ImportCancel").field("id", id).finish(),
            Self::List { after, limit } => f.debug_struct("List").field("after", after).field("limit", limit).finish(),
            Self::Trash { after, limit } => f.debug_struct("Trash").field("after", after).field("limit", limit).finish(),
            Self::Delete { canvas, expected_epoch } => f.debug_struct("Delete").field("canvas", canvas).field("expected_epoch", expected_epoch).finish(),
            Self::RestoreOriginal { canvas, expected_epoch } => {
                f.debug_struct("RestoreOriginal").field("canvas", canvas).field("expected_epoch", expected_epoch).finish()
            }
            Self::Info { canvas } => f.debug_struct("Info").field("canvas", canvas).finish(),
            Self::Members { canvas, after, limit } => f.debug_struct("Members").field("canvas", canvas).field("after", after).field("limit", limit).finish(),
            Self::People { after, limit } => f.debug_struct("People").field("after", after).field("limit", limit).finish(),
            Self::PrepareGameMedia { canvas, source } => f.debug_struct("PrepareGameMedia").field("canvas", canvas).field("source", source).finish(),
            Self::RemixGame { operation, room } => f.debug_struct("RemixGame").field("operation", operation).field("room", room).finish(),
            Self::RemixCanvas { operation, source_canvas, source_media } => {
                f.debug_struct("RemixCanvas").field("operation", operation).field("source_canvas", source_canvas).field("source_media", source_media).finish()
            }
            Self::RemixStroke { operation } => f.debug_struct("RemixStroke").field("operation", operation).finish(),
            Self::FetchMedia { canvas, hash, offset } => {
                f.debug_struct("FetchMedia").field("canvas", canvas).field("hash", hash).field("offset", offset).finish()
            }
            Self::UploadPatchChunk { canvas, hash, total_bytes, offset, bytes } => f
                .debug_struct("UploadPatchChunk")
                .field("canvas", canvas)
                .field("hash", hash)
                .field("total_bytes", total_bytes)
                .field("offset", offset)
                .field("bytes", bytes)
                .finish(),
            Self::Invite { canvas, id, recipient, secret: _, expires_at_ms } => f
                .debug_struct("Invite")
                .field("canvas", canvas)
                .field("id", id)
                .field("recipient", recipient)
                .field("secret", &"<redacted>")
                .field("expires_at_ms", expires_at_ms)
                .finish(),
            Self::CancelInvite { canvas, id } => f.debug_struct("CancelInvite").field("canvas", canvas).field("id", id).finish(),
            Self::PreviewInvite { code_or_token: _ } => f.debug_struct("PreviewInvite").field("code_or_token", &"<redacted>").finish(),
            Self::Accept { canvas, id, secret: _ } => f.debug_struct("Accept").field("canvas", canvas).field("id", id).field("secret", &"<redacted>").finish(),
            Self::AcceptCode { code_or_token: _ } => f.debug_struct("AcceptCode").field("code_or_token", &"<redacted>").finish(),
            Self::GetPrefs { canvas } => f.debug_struct("GetPrefs").field("canvas", canvas).finish(),
            Self::PutPrefs { canvas, reviewed_revision, bookmarks, bookmarks_updated_ms } => f
                .debug_struct("PutPrefs")
                .field("canvas", canvas)
                .field("reviewed_revision", reviewed_revision)
                .field("bookmarks", bookmarks)
                .field("bookmarks_updated_ms", bookmarks_updated_ms)
                .finish(),
            Self::Remove { canvas, member } => f.debug_struct("Remove").field("canvas", canvas).field("member", member).finish(),
            Self::Leave { canvas } => f.debug_struct("Leave").field("canvas", canvas).finish(),
            Self::Append { operation } => f.debug_struct("Append").field("operation", operation).finish(),
            Self::AppendBatch { operations } => f.debug_struct("AppendBatch").field("operations", operations).finish(),
            Self::Events { canvas, after, through, limit } => {
                f.debug_struct("Events").field("canvas", canvas).field("after", after).field("through", through).field("limit", limit).finish()
            }
            Self::CheckpointMeta { canvas } => f.debug_struct("CheckpointMeta").field("canvas", canvas).finish(),
            Self::CheckpointChunk { canvas, revision, compressed_sha256, offset, len } => f
                .debug_struct("CheckpointChunk")
                .field("canvas", canvas)
                .field("revision", revision)
                .field("compressed_sha256", compressed_sha256)
                .field("offset", offset)
                .field("len", len)
                .finish(),
            Self::Presence { canvas, epoch, camera, preview, cursor, stroke, active_layer } => f
                .debug_struct("Presence")
                .field("canvas", canvas)
                .field("epoch", epoch)
                .field("camera", camera)
                .field("preview", preview)
                .field("cursor", cursor)
                .field("stroke", stroke)
                .field("active_layer", active_layer)
                .finish(),
            Self::Peers { canvas } => f.debug_struct("Peers").field("canvas", canvas).finish(),
            Self::PresenceOpen { canvas, epoch, nonce } => {
                f.debug_struct("PresenceOpen").field("canvas", canvas).field("epoch", epoch).field("nonce", nonce).finish()
            }
            Self::PresenceUpdate { canvas, epoch, stream, serial, camera, preview, cursor, stroke, active_layer } => f
                .debug_struct("PresenceUpdate")
                .field("canvas", canvas)
                .field("epoch", epoch)
                .field("stream", stream)
                .field("serial", serial)
                .field("camera", camera)
                .field("preview", preview)
                .field("cursor", cursor)
                .field("stroke", stroke)
                .field("active_layer", active_layer)
                .finish(),
            Self::PresenceRead { canvas, stream } => f.debug_struct("PresenceRead").field("canvas", canvas).field("stream", stream).finish(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImportObject {
    Manifest {},
    Asset { hash: AssetHash },
}

/// Explicit playback choices applied to an authorized terminal game, never claimed authorship.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameMediaSource {
    pub room: SourceId,
    pub game: SourceId,
    pub chain: u8,
    pub frame: Option<u16>,
    pub fps: u8,
    pub looping: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedMedia {
    pub frames: Vec<MediaFrame>,
    pub looping: bool,
    pub provenance: Provenance,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Person {
    pub profile: OwnerId,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanvasSummary {
    pub canvas: CanvasId,
    pub owner: OwnerId,
    pub name: String,
    /// Immutable revision-zero label so replay reconstructs the identical canonical seed after rename.
    pub initial_name: String,
    pub revision: u64,
    /// This viewer's current grant; a revoked queue can never acquire a new epoch implicitly.
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_origin: Option<Box<crate::shared::ImportOrigin>>,
    #[serde(default)]
    pub updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub profile: OwnerId,
    pub owner: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrashedCanvas {
    pub canvas: CanvasId,
    pub name: String,
    pub revision: u64,
    pub deleted_at_ms: u64,
    /// Post-delete grant, required to reject delayed deletion/restoration retries.
    pub owner_epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub profile: OwnerId,
    pub device: DeviceId,
    pub camera: Camera,
    pub preview: Vec<[f64; 2]>,
    pub cursor: Option<Point>,
    pub stroke: Option<PreviewStyle>,
    pub expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "crate::is_zero_u8")]
    pub active_layer: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewStyle {
    pub id: StrokeId,
    pub anchor: RegionKey,
    pub width: f64,
    pub color: Srgba,
    pub erase: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brush: Option<Box<crate::brush::StrokeBrush>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<Vec<crate::brush::StrokeSample>>,
    #[serde(default, skip_serializing_if = "crate::is_zero_u8")]
    pub layer: u8,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub preserve_alpha: bool,
}

/// Immutable pinned checkpoint metadata returned by `Action::CheckpointMeta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRef {
    pub canvas: CanvasId,
    pub revision: u64,
    pub schema_ver: u32,
    pub chain_hash: AssetHash,
    pub state_hash: AssetHash,
    pub compressed_sha256: AssetHash,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
}

impl CheckpointRef {
    pub fn validate(&self) -> crate::Result<()> {
        if self.revision == 0
            || self.revision > i64::MAX as u64
            || !matches!(self.schema_ver, crate::shared::SHARED_SCHEMA | crate::shared::SHARED_SCHEMA_BRUSH | crate::shared::SHARED_SCHEMA_CREATIVE)
            || self.compressed_bytes == 0
            || self.compressed_bytes > MAX_CHECKPOINT_COMPRESSED_BYTES
            || self.uncompressed_bytes == 0
            || self.uncompressed_bytes > MAX_CHECKPOINT_UNCOMPRESSED_BYTES
        {
            return Err(crate::Error::Limit("checkpoint metadata"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Identity {
        profile: OwnerId,
        device: DeviceId,
    },
    Canvas {
        info: CanvasSummary,
    },
    ImportProgress {
        id: OpId,
        object: ImportObject,
        received: u64,
        total: u64,
    },
    Canvases {
        items: Vec<CanvasSummary>,
        next: Option<CanvasId>,
    },
    Trash {
        items: Vec<TrashedCanvas>,
        next: Option<CanvasId>,
    },
    Members {
        items: Vec<Member>,
        next: Option<OwnerId>,
    },
    People {
        items: Vec<Person>,
        next: Option<OwnerId>,
    },
    MediaPrepared {
        media: Box<PreparedMedia>,
    },
    MediaChunk {
        #[serde(with = "serde_media_b64")]
        bytes: Vec<u8>,
        total: u64,
    },
    PatchChunk {
        complete: bool,
        received_bytes: u64,
    },
    Invited {
        id: OpId,
        expires_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        short_code: Option<String>,
    },
    InvitePreview {
        canvas: CanvasId,
        invite: OpId,
        name: String,
        owner_label: String,
        member_count: u32,
        expires_at_ms: u64,
    },
    Prefs {
        canvas: CanvasId,
        reviewed_revision: u64,
        bookmarks: Vec<PrefBookmark>,
        bookmarks_updated_ms: u64,
    },
    Done,
    Accepted {
        event: Box<AcceptedOp>,
    },
    AcceptedBatch {
        events: Vec<AcceptedOp>,
    },
    Events {
        events: Vec<AcceptedOp>,
        through: u64,
        next: Option<u64>,
    },
    CheckpointMeta {
        checkpoint: Option<CheckpointRef>,
    },
    CheckpointChunk {
        revision: u64,
        compressed_sha256: AssetHash,
        offset: u64,
        #[serde(with = "serde_b64")]
        bytes: Vec<u8>,
        total: u64,
    },
    Peers {
        peers: Vec<Peer>,
    },
    PresenceReady {
        canvas: CanvasId,
        epoch: u64,
        nonce: OpId,
        stream: OpId,
    },
    /// Observation orders snapshots in the authority's execution order, within this stream.
    PresenceSnapshot {
        canvas: CanvasId,
        stream: OpId,
        observation: u64,
        peers: Vec<Peer>,
    },
}

impl Request {
    pub fn decode(bytes: &[u8]) -> crate::Result<Self> {
        if bytes.len() > MAX_REQUEST_BYTES {
            return Err(crate::Error::Limit("canvas request bytes"));
        }
        let value: Self = serde_json::from_slice(bytes).map_err(|_| crate::Error::Invalid("canvas request"))?;
        if value.version != VERSION {
            return Err(crate::Error::Invalid("canvas protocol version; upgrade before reconnecting"));
        }
        value.validate_bounds()?;
        Ok(value)
    }
    /// Also used by adapters that parse separately to report version mismatch.
    pub fn validate_bounds(&self) -> crate::Result<()> {
        use crate::shared::archive_import::{MAX_CHUNK_BYTES, MAX_MANIFEST_BYTES, MAX_TOTAL_BYTES};
        match &self.action {
            Action::ImportBegin { manifest_bytes, total_bytes, .. }
                if *manifest_bytes == 0 || *manifest_bytes > MAX_MANIFEST_BYTES || *total_bytes < *manifest_bytes || *total_bytes > MAX_TOTAL_BYTES =>
            {
                return Err(crate::Error::Limit("archive import size"));
            }
            Action::ImportChunk { offset, bytes, .. }
                if bytes.is_empty() || bytes.len() > MAX_CHUNK_BYTES || offset.checked_add(bytes.len() as u64).is_none_or(|end| end > MAX_TOTAL_BYTES) =>
            {
                return Err(crate::Error::Limit("archive import chunk"));
            }
            Action::UploadPatchChunk { total_bytes, offset, bytes, .. }
                if *total_bytes == 0
                    || *total_bytes > crate::shared::MAX_PATCH_RGBA_BYTES
                    || bytes.is_empty()
                    || bytes.len() > MAX_MEDIA_CHUNK_BYTES
                    || offset.checked_add(bytes.len() as u64).is_none_or(|end| end > *total_bytes) =>
            {
                return Err(crate::Error::Limit("patch upload chunk bounds"));
            }
            Action::CheckpointChunk { revision, offset, len, .. }
                if *revision == 0
                    || *revision > i64::MAX as u64
                    || *len == 0
                    || *len > MAX_CHECKPOINT_CHUNK_BYTES
                    || offset.checked_add(u64::from(*len)).is_none_or(|end| end > MAX_CHECKPOINT_COMPRESSED_BYTES) =>
            {
                return Err(crate::Error::Limit("checkpoint chunk bounds"));
            }
            Action::PreviewInvite { code_or_token } | Action::AcceptCode { code_or_token } => {
                let trimmed = code_or_token.trim();
                if trimmed.is_empty() || code_or_token.len() > MAX_INVITE_CODE_OR_TOKEN_BYTES || code_or_token.chars().any(char::is_control) {
                    return Err(crate::Error::Invalid("invite code or token"));
                }
            }
            Action::PutPrefs { canvas, reviewed_revision, bookmarks, bookmarks_updated_ms } => {
                if *reviewed_revision > i64::MAX as u64 || *bookmarks_updated_ms > i64::MAX as u64 {
                    return Err(crate::Error::Limit("profile preferences bounds"));
                }
                if let Some(bookmarks) = bookmarks {
                    validate_pref_bookmarks(*canvas, bookmarks)?;
                }
            }
            Action::AppendBatch { operations } => {
                validate_append_batch(operations)?;
            }
            Action::Presence { canvas, camera, preview, cursor, stroke, active_layer, .. }
            | Action::PresenceUpdate { canvas, camera, preview, cursor, stroke, active_layer, .. } => {
                let placeholder_owner = OwnerId::new("11111111111111111111111111111111")?;
                validate_presence_fields(*canvas, placeholder_owner, camera, preview, *cursor, stroke.as_ref(), *active_layer)?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Validate `Action::AppendBatch` wire invariants:
/// non-empty, `<= MAX_APPEND_BATCH`, uniform `(canvas, author, device, authority_epoch)`,
/// strictly consecutive `sequence`, unique `OpId`s, no `PlaceMedia`/`CopyStroke`, and valid ops.
pub fn validate_append_batch(operations: &[WorldOp]) -> crate::Result<()> {
    let Some(first) = operations.first() else {
        return Err(crate::Error::Invalid("empty append batch"));
    };
    if operations.len() > MAX_APPEND_BATCH {
        return Err(crate::Error::Limit("append batch size"));
    }
    let mut seen_ids = std::collections::BTreeSet::new();
    for (idx, op) in operations.iter().enumerate() {
        if op.canvas != first.canvas || op.author != first.author || op.device != first.device || op.authority_epoch != first.authority_epoch {
            return Err(crate::Error::Invalid("append batch envelope mismatch"));
        }
        let expected_seq = first.sequence.checked_add(idx as u64).ok_or(crate::Error::Limit("append batch sequence"))?;
        if op.sequence != expected_seq {
            return Err(crate::Error::Invalid("append batch sequence must be strictly consecutive"));
        }
        if !seen_ids.insert(op.id) {
            return Err(crate::Error::Invalid("duplicate operation id in append batch"));
        }
        if matches!(op.action, crate::shared::Edit::PlaceMedia { .. } | crate::shared::Edit::CopyStroke { .. }) {
            return Err(crate::Error::Invalid("append batch cannot include remix operations"));
        }
        op.validate().map_err(|err| match err {
            crate::shared::Error::Limit(msg) => crate::Error::Limit(msg),
            crate::shared::Error::Scene(scene_err) => scene_err,
            _ => crate::Error::Invalid("append batch operation"),
        })?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum WsClientFrame {
    SubscribeCanvas {
        canvas: CanvasId,
        epoch: u64,
    },
    UnsubscribeCanvas {
        canvas: CanvasId,
    },
    SubscribeRoom {
        room: RoomId,
        epoch: u64,
    },
    UnsubscribeRoom {
        room: RoomId,
    },
    Presence {
        canvas: CanvasId,
        epoch: u64,
        camera: Camera,
        preview: Vec<[f64; 2]>,
        #[serde(default)]
        cursor: Option<Point>,
        #[serde(default)]
        stroke: Option<PreviewStyle>,
        #[serde(default, skip_serializing_if = "crate::is_zero_u8")]
        active_layer: u8,
    },
    Ping {
        seq: u64,
    },
}

pub fn validate_pref_bookmarks(canvas: CanvasId, bookmarks: &[PrefBookmark]) -> crate::Result<()> {
    if bookmarks.len() > MAX_PREF_BOOKMARKS {
        return Err(crate::Error::Limit("canvas bookmarks"));
    }
    for bookmark in bookmarks {
        if bookmark.camera.canvas != canvas {
            return Err(crate::Error::Canvas);
        }
        crate::validate_name(&bookmark.name)?;
        crate::coordinates::center(&bookmark.camera)?;
    }
    let bytes = serde_json::to_vec(bookmarks).map_err(|_| crate::Error::Invalid("canvas bookmarks"))?;
    if bytes.len() > MAX_PREF_BOOKMARKS_BYTES {
        return Err(crate::Error::Limit("canvas bookmarks bytes"));
    }
    Ok(())
}

pub fn normalize_short_invite_code(raw: &str) -> crate::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 12 || !trimmed.bytes().all(|b| b == b'-' || b.is_ascii_alphanumeric()) {
        return Err(crate::Error::Invalid("short invite code"));
    }
    let mut canonical = String::with_capacity(SHORT_INVITE_LEN);
    let mut dashes = 0usize;
    for byte in trimmed.bytes() {
        if byte == b'-' {
            dashes += 1;
            continue;
        }
        let upper = byte.to_ascii_uppercase();
        if !SHORT_INVITE_ALPHABET.contains(&upper) {
            return Err(crate::Error::Invalid("short invite code"));
        }
        canonical.push(char::from(upper));
    }
    if dashes > 3 || canonical.len() != SHORT_INVITE_LEN {
        return Err(crate::Error::Invalid("short invite code"));
    }
    Ok(canonical)
}

pub fn format_short_invite_code(canonical: &str) -> crate::Result<String> {
    let normalized = normalize_short_invite_code(canonical)?;
    if canonical != normalized {
        return Err(crate::Error::Invalid("short invite code"));
    }
    let (left, right) = normalized.split_at(4);
    Ok(format!("{left}-{right}"))
}

pub fn short_invite_code_from_bytes(random: &[u8; 16]) -> String {
    const SPACE: u128 = 656_100_000_000; // 30^8
    let mut value = u128::from_le_bytes(*random) % SPACE;
    let mut chars = [b'2'; SHORT_INVITE_LEN];
    for slot in chars.iter_mut().rev() {
        let digit = (value % 30) as usize;
        value /= 30;
        *slot = SHORT_INVITE_ALPHABET[digit];
    }
    String::from_utf8(chars.to_vec()).unwrap_or_default()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WsServerFrame {
    SubscribedCanvas { canvas: CanvasId, epoch: u64, revision: u64 },
    SubscribedRoom { room: RoomId, epoch: u64, revision: u64 },
    CanvasRevision { canvas: CanvasId, revision: u64, epoch: u64 },
    CanvasMembersChanged { canvas: CanvasId },
    CanvasPresence { canvas: CanvasId, peers: Vec<Peer> },
    RoomRevision { room: RoomId, revision: u64, epoch: u64 },
    Kicked { canvas: Option<CanvasId>, room: Option<RoomId>, reason: String },
    Pong { seq: u64 },
}

fn validate_presence_fields(
    canvas: CanvasId,
    owner: OwnerId,
    camera: &Camera,
    preview: &[[f64; 2]],
    cursor: Option<Point>,
    stroke: Option<&PreviewStyle>,
    active_layer: u8,
) -> crate::Result<()> {
    if usize::from(active_layer) >= crate::LAYER_COUNT {
        return Err(crate::Error::Invalid("presence active layer"));
    }
    if camera.canvas != canvas || preview.len() > MAX_PREVIEW_POINTS || preview.iter().flatten().any(|n| !n.is_finite() || n.abs() > crate::MAX_STROKE_LOCAL) {
        return Err(crate::Error::Invalid("canvas presence"));
    }
    crate::coordinates::center(camera).map_err(|_| crate::Error::Invalid("presence camera"))?;
    if let Some(cursor) = cursor {
        crate::coordinates::validate_point(cursor).map_err(|_| crate::Error::Invalid("presence cursor"))?;
    }
    if let Some(style) = stroke {
        let candidate = crate::Stroke {
            id: style.id,
            canvas,
            owner,
            revision: 0,
            anchor: style.anchor,
            points: preview.to_vec(),
            width: style.width,
            color: style.color,
            erase: style.erase,
            brush: style.brush.clone(),
            samples: style.samples.clone(),
            layer: style.layer,
            preserve_alpha: style.preserve_alpha,
        };
        candidate.validate_preview().map_err(|_| crate::Error::Invalid("presence stroke preview"))?;
    } else if !preview.is_empty() {
        return Err(crate::Error::Invalid("preview points require a stable stroke identity/style"));
    }
    Ok(())
}

impl WsClientFrame {
    pub fn decode(bytes: &[u8]) -> crate::Result<Self> {
        if bytes.len() > MAX_WS_FRAME_BYTES {
            return Err(crate::Error::Limit("ws client frame bytes"));
        }
        let frame: Self = serde_json::from_slice(bytes).map_err(|_| crate::Error::Invalid("ws client frame"))?;
        frame.validate_bounds()?;
        Ok(frame)
    }

    pub fn validate_bounds(&self) -> crate::Result<()> {
        if let Self::Presence { canvas, camera, preview, cursor, stroke, active_layer, .. } = self {
            let placeholder_owner = OwnerId::new("11111111111111111111111111111111")?;
            validate_presence_fields(*canvas, placeholder_owner, camera, preview, *cursor, stroke.as_ref(), *active_layer)?;
        }
        Ok(())
    }
}

impl WsServerFrame {
    pub fn decode(bytes: &[u8]) -> crate::Result<Self> {
        if bytes.len() > MAX_WS_FRAME_BYTES {
            return Err(crate::Error::Limit("ws server frame bytes"));
        }
        let frame: Self = serde_json::from_slice(bytes).map_err(|_| crate::Error::Invalid("ws server frame"))?;
        frame.validate_bounds()?;
        Ok(frame)
    }

    pub fn validate_bounds(&self) -> crate::Result<()> {
        match self {
            Self::CanvasPresence { canvas, peers } => {
                if peers.len() > MAX_WS_PEERS {
                    return Err(crate::Error::Limit("ws presence peers"));
                }
                for peer in peers {
                    validate_presence_fields(*canvas, peer.profile, &peer.camera, &peer.preview, peer.cursor, peer.stroke.as_ref(), peer.active_layer)?;
                }
            }
            Self::Kicked { reason, .. } if reason.len() > MAX_WS_REASON_BYTES => {
                return Err(crate::Error::Limit("ws kick reason"));
            }
            _ => {}
        }
        Ok(())
    }
}

fn serialize_b64<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    serializer.serialize_str(&encoded)
}

fn deserialize_b64<'de, D: serde::Deserializer<'de>>(deserializer: D, max_bytes: usize, label: &'static str) -> Result<Vec<u8>, D::Error> {
    use base64::Engine;
    let s = String::deserialize(deserializer)?;
    let max_b64_len = max_bytes.div_ceil(3).saturating_mul(4);
    if s.len() > max_b64_len {
        return Err(serde::de::Error::custom(format!("{label} exceeds maximum size")));
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(&s).map_err(serde::de::Error::custom)?;
    if decoded.len() > max_bytes {
        return Err(serde::de::Error::custom(format!("{label} exceeds maximum size")));
    }
    Ok(decoded)
}

macro_rules! serde_b64_module {
    ($mod_name:ident, $max_bytes:expr, $label:expr) => {
        mod $mod_name {
            use serde::{Deserializer, Serializer};

            pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
                super::serialize_b64(bytes, serializer)
            }

            pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
                super::deserialize_b64(deserializer, $max_bytes, $label)
            }
        }
    };
}

serde_b64_module!(serde_b64, super::MAX_CHECKPOINT_CHUNK_BYTES as usize, "checkpoint chunk");
serde_b64_module!(serde_import_b64, crate::shared::archive_import::MAX_CHUNK_BYTES, "archive import chunk");
serde_b64_module!(serde_media_b64, super::MAX_MEDIA_CHUNK_BYTES, "media chunk");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinates;
    use crate::shared::archive_import::MAX_CHUNK_BYTES;

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    #[test]
    fn wire_version_is_v8_and_chunks_use_compact_base64() {
        assert_eq!(VERSION, 8);
        let v7 = serde_json::to_vec(&Request { version: 7, action: Action::Identity {} }).unwrap();
        assert!(Request::decode(&v7).is_err(), "v7 request must be rejected on v8 wire");
        let id = OpId::new(&hex(1)).unwrap();
        let req =
            Request { version: VERSION, action: Action::ImportChunk { id, object: ImportObject::Manifest {}, offset: 0, bytes: vec![0xAB; MAX_CHUNK_BYTES] } };
        let encoded = serde_json::to_vec(&req).unwrap();
        let text = std::str::from_utf8(&encoded).unwrap();
        assert!(!text.contains("[171,171"), "ImportChunk must encode as base64, not JSON integer array");
        assert!(encoded.len() < MAX_REQUEST_BYTES);
        let decoded = Request::decode(&encoded).unwrap();
        assert!(matches!(decoded.action, Action::ImportChunk { bytes, .. } if bytes.len() == MAX_CHUNK_BYTES && bytes.iter().all(|b| *b == 0xAB)));

        // Legacy raw integer array on ImportChunk is rejected on v5 wire.
        let legacy_import = serde_json::json!({
            "version": VERSION,
            "action": {
                "kind": "import_chunk",
                "id": hex(1),
                "object": { "kind": "manifest" },
                "offset": 0,
                "bytes": [1, 2, 3],
            }
        });
        assert!(Request::decode(&serde_json::to_vec(&legacy_import).unwrap()).is_err());

        // Oversized base64 ImportChunk is rejected even when under MAX_REQUEST_BYTES.
        let oversized_import = serde_json::to_vec(&Request {
            version: VERSION,
            action: Action::ImportChunk { id, object: ImportObject::Manifest {}, offset: 0, bytes: vec![1; MAX_CHUNK_BYTES + 1] },
        })
        .unwrap();
        assert!(Request::decode(&oversized_import).is_err());

        // MediaChunk uses base64 bounded to MAX_MEDIA_CHUNK_BYTES.
        let media = Response::MediaChunk { bytes: vec![0xCD; MAX_MEDIA_CHUNK_BYTES], total: MAX_MEDIA_CHUNK_BYTES as u64 };
        let media_json = serde_json::to_vec(&media).unwrap();
        assert!(!std::str::from_utf8(&media_json).unwrap().contains("[205,205"));
        let decoded_media: Response = serde_json::from_slice(&media_json).unwrap();
        assert!(matches!(decoded_media, Response::MediaChunk { bytes, .. } if bytes.len() == MAX_MEDIA_CHUNK_BYTES));

        let oversized_media = serde_json::to_vec(&Response::MediaChunk { bytes: vec![1; MAX_MEDIA_CHUNK_BYTES + 1], total: 1 }).unwrap();
        assert!(serde_json::from_slice::<Response>(&oversized_media).is_err());
        let legacy_media = serde_json::json!({
            "kind": "media_chunk",
            "bytes": [1, 2, 3],
            "total": 3,
        });
        assert!(serde_json::from_slice::<Response>(&serde_json::to_vec(&legacy_media).unwrap()).is_err());
    }

    #[test]
    fn ws_frames_round_trip_and_reject_oversized_or_invalid_payloads() {
        let canvas = CanvasId::new(&hex(10)).unwrap();
        let room = RoomId::new(&hex(20)).unwrap();
        let profile = OwnerId::new(&hex(30)).unwrap();
        let device = DeviceId::new(&hex(40)).unwrap();
        let camera = coordinates::home(canvas);
        let style = PreviewStyle {
            id: StrokeId::new(&hex(50)).unwrap(),
            anchor: camera.region,
            width: 4.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 0,
            preserve_alpha: false,
        };

        let client_frames = [
            WsClientFrame::SubscribeCanvas { canvas, epoch: 1 },
            WsClientFrame::UnsubscribeCanvas { canvas },
            WsClientFrame::SubscribeRoom { room, epoch: 0 },
            WsClientFrame::UnsubscribeRoom { room },
            WsClientFrame::Presence {
                canvas,
                epoch: 1,
                camera: camera.clone(),
                preview: vec![[0.0, 0.0], [10.0, 10.0]],
                cursor: Some(Point::default()),
                stroke: Some(style.clone()),
                active_layer: 2,
            },
            WsClientFrame::Ping { seq: 42 },
        ];
        for frame in &client_frames {
            let encoded = serde_json::to_vec(frame).unwrap();
            let decoded = WsClientFrame::decode(&encoded).unwrap();
            assert_eq!(&decoded, frame);
        }

        let server_frames = [
            WsServerFrame::SubscribedCanvas { canvas, epoch: 1, revision: 9 },
            WsServerFrame::SubscribedRoom { room, epoch: 0, revision: 3 },
            WsServerFrame::CanvasRevision { canvas, revision: 10, epoch: 1 },
            WsServerFrame::CanvasMembersChanged { canvas },
            WsServerFrame::CanvasPresence {
                canvas,
                peers: vec![Peer {
                    profile,
                    device,
                    camera: camera.clone(),
                    preview: vec![[1.0, 2.0]],
                    cursor: None,
                    stroke: Some(style),
                    expires_at_ms: 99_999,
                    active_layer: 3,
                }],
            },
            WsServerFrame::RoomRevision { room, revision: 4, epoch: 1 },
            WsServerFrame::Kicked { canvas: Some(canvas), room: None, reason: "revoked".into() },
            WsServerFrame::Pong { seq: 42 },
        ];
        for frame in &server_frames {
            let encoded = serde_json::to_vec(frame).unwrap();
            let decoded = WsServerFrame::decode(&encoded).unwrap();
            assert_eq!(&decoded, frame);
        }

        // Oversized frame rejected.
        assert!(WsClientFrame::decode(&vec![b' '; MAX_WS_FRAME_BYTES + 1]).is_err());
        assert!(WsServerFrame::decode(&vec![b' '; MAX_WS_FRAME_BYTES + 1]).is_err());

        // Unknown fields rejected.
        let unknown = serde_json::json!({"kind": "ping", "seq": 1, "extra": true});
        assert!(WsClientFrame::decode(&serde_json::to_vec(&unknown).unwrap()).is_err());

        // Preview points without stroke style rejected; mismatched camera canvas rejected.
        let bad_preview =
            WsClientFrame::Presence { canvas, epoch: 1, camera: camera.clone(), preview: vec![[0.0, 0.0]], cursor: None, stroke: None, active_layer: 0 };
        assert!(WsClientFrame::decode(&serde_json::to_vec(&bad_preview).unwrap()).is_err());

        let wrong_canvas = CanvasId::new(&hex(99)).unwrap();
        let bad_cam =
            WsClientFrame::Presence { canvas, epoch: 1, camera: coordinates::home(wrong_canvas), preview: vec![], cursor: None, stroke: None, active_layer: 0 };
        assert!(WsClientFrame::decode(&serde_json::to_vec(&bad_cam).unwrap()).is_err());

        let bad_layer = WsClientFrame::Presence { canvas, epoch: 1, camera, preview: vec![], cursor: None, stroke: None, active_layer: 8 };
        assert!(WsClientFrame::decode(&serde_json::to_vec(&bad_layer).unwrap()).is_err());

        let long_kick = WsServerFrame::Kicked { canvas: None, room: Some(room), reason: "x".repeat(MAX_WS_REASON_BYTES + 1) };
        assert!(WsServerFrame::decode(&serde_json::to_vec(&long_kick).unwrap()).is_err());
    }

    #[test]
    fn short_invite_code_normalization_formatting_and_prefs_bounds() {
        let code = short_invite_code_from_bytes(&[0x5A; 16]);
        assert_eq!(code.len(), SHORT_INVITE_LEN);
        assert!(code.bytes().all(|b| SHORT_INVITE_ALPHABET.contains(&b)));
        let formatted = format_short_invite_code(&code).unwrap();
        assert_eq!(formatted.len(), 9);
        assert_eq!(formatted.as_bytes()[4], b'-');
        assert_eq!(normalize_short_invite_code(&formatted).unwrap(), code);
        assert_eq!(normalize_short_invite_code(&formatted.to_ascii_lowercase()).unwrap(), code);
        assert_eq!(normalize_short_invite_code(&format!("  {}  ", code.to_ascii_lowercase())).unwrap(), code);

        // Ambiguous characters (0/O, 1/I/L, U), wrong lengths, and control chars rejected.
        for bad in
            ["", "ABCD", "ABCD-EFG", "ABCD-EFGHJ", "0BCD-EFGH", "OBCD-EFGH", "1BCD-EFGH", "IBCD-EFGH", "LBCD-EFGH", "UBCD-EFGH", "ABCD EFGH", "ABCD\nEFGH"]
        {
            assert!(normalize_short_invite_code(bad).is_err(), "expected {bad:?} to fail");
        }

        let canvas = CanvasId::new(&hex(77)).unwrap();
        let other = CanvasId::new(&hex(78)).unwrap();
        let cam = coordinates::home(canvas);
        let valid_bm = PrefBookmark { name: "Detail".into(), camera: cam.clone() };
        validate_pref_bookmarks(canvas, std::slice::from_ref(&valid_bm)).unwrap();
        assert!(validate_pref_bookmarks(other, std::slice::from_ref(&valid_bm)).is_err());
        assert!(validate_pref_bookmarks(canvas, &vec![valid_bm.clone(); MAX_PREF_BOOKMARKS + 1]).is_err());

        // > 32 KiB JSON rejected even when entry count <= 128.
        let wide_name = "\\".repeat(96);
        let many_long: Vec<PrefBookmark> = (0..128).map(|i| PrefBookmark { name: format!("{}{i:03}", &wide_name[..93]), camera: cam.clone() }).collect();
        let req = Request { version: VERSION, action: Action::PutPrefs { canvas, reviewed_revision: 1, bookmarks: Some(many_long), bookmarks_updated_ms: 10 } };
        let encoded = serde_json::to_vec(&req).unwrap();
        assert!(Request::decode(&encoded).is_err());
    }

    #[test]
    fn action_debug_redacts_secrets_and_invite_codes() {
        let canvas = CanvasId::new(&hex(79)).unwrap();
        let id = OpId::new(&hex(80)).unwrap();
        let recipient = OwnerId::new(&hex(81)).unwrap();
        let secret = "super-secret-capability-token-value";
        let code = "ABCD-EFGH-SECRET-INVITE";

        let invite = Action::Invite { canvas, id, recipient, secret: secret.into(), expires_at_ms: 12345 };
        let accept = Action::Accept { canvas, id, secret: secret.into() };
        let preview = Action::PreviewInvite { code_or_token: code.into() };
        let accept_code = Action::AcceptCode { code_or_token: code.into() };

        for dbg in [format!("{invite:?}"), format!("{accept:?}"), format!("{:?}", Request { version: VERSION, action: invite })] {
            assert!(!dbg.contains(secret), "secret leaked in Debug output: {dbg}");
            assert!(dbg.contains("<redacted>"));
        }
        for dbg in [format!("{preview:?}"), format!("{accept_code:?}"), format!("{:?}", Request { version: VERSION, action: accept_code })] {
            assert!(!dbg.contains(code), "invite code leaked in Debug output: {dbg}");
            assert!(dbg.contains("<redacted>"));
        }
    }
}
