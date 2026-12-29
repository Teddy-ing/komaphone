//! Per-canvas on-disk checkpoint (`checkpoint.kz1`), append-only event log (`events.log`),
//! and viewer state (`view.json`).
//!
//! Uses canonical `photocraft_scene::shared::event_codec` (`HIC-04`) for both `checkpoint.kz1`
//! and `events.log` payload compression, with length-prefixed SHA-256 framing and graceful
//! tail-truncation recovery on mid-write crashes.
use super::fs_util::{
    canonicalize_existing_root, canvas_dir, checkpoint_path, ensure_canonical_dir, events_log_path, read_file_bounded, rename_with_retry, unique_temp_name,
    view_path, write_blob_in_dir, write_file_atomic,
};
use crate::{
    Error, Result,
    world_queue::{MAX_VIEWER_BYTES, ViewerState},
};
use photocraft_scene::{
    CanvasId, OwnerId, is_hex64, sha256_hex,
    shared::{
        AcceptedOp, MAX_EVENT_PAGE, WorldCheckpoint, WorldState, chain_hash_init, chain_hash_step,
        event_codec::{CodecError, decode_event_body, encode_event_body},
        media::{AssetHash, MAX_FRAME_BYTES},
    },
    world_protocol as wire,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const EVENT_FRAME_MAGIC: &[u8; 4] = b"KLE1";
const EVENT_HEADER_LEN: usize = 4 + 4 + 32;
const CHECKPOINT_FILE_SCHEMA: u32 = 1;
const MAX_EVENT_BYTES: usize = wire::MAX_REQUEST_BYTES + 1024;
pub const LOCAL_CHECKPOINT_STRIDE: u64 = 256;
pub(super) const MAX_THUMB_BYTES: usize = 512 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckpointRecord {
    schema: u32,
    chain_hash: String,
    state_hash: String,
    log_byte_offset: u64,
    checkpoint: WorldCheckpoint,
}

pub(super) struct LoadedCanvas {
    pub(super) world: WorldState,
    pub(super) chain_hash: String,
    pub(super) last_checkpoint_rev: u64,
    pub(super) log_byte_offset: u64,
}

fn codec_err(err: CodecError) -> Error {
    match err {
        CodecError::TooLarge => Error::Invalid("Local canvas record exceeds size limit".into()),
        CodecError::CompressionFailed | CodecError::DecompressionFailed => Error::Storage("Local canvas compression/decompression failed".into()),
    }
}

fn frame_checksum(payload_len: u32, payload: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(EVENT_FRAME_MAGIC);
    h.update(payload_len.to_le_bytes());
    h.update(payload);
    h.finalize().into()
}

pub(super) fn encode_event_frame(event: &AcceptedOp) -> Result<(Vec<u8>, String)> {
    let json = serde_json::to_vec(event).map_err(|_| Error::Invalid("Cannot encode local canvas event".into()))?;
    if json.len() > MAX_EVENT_BYTES {
        return Err(Error::Invalid("Local canvas event exceeds maximum byte limit".into()));
    }
    let event_hash = sha256_hex(&json);
    let payload = encode_event_body(&json).map_err(codec_err)?;
    if payload.len() > MAX_EVENT_BYTES {
        return Err(Error::Invalid("Encoded local canvas event exceeds maximum byte limit".into()));
    }
    let payload_len = u32::try_from(payload.len()).map_err(|_| Error::Invalid("Local canvas event length overflow".into()))?;
    let digest = frame_checksum(payload_len, &payload);
    let mut frame = Vec::with_capacity(EVENT_HEADER_LEN.saturating_add(payload.len()));
    frame.extend_from_slice(EVENT_FRAME_MAGIC);
    frame.extend_from_slice(&payload_len.to_le_bytes());
    frame.extend_from_slice(&digest);
    frame.extend_from_slice(&payload);
    Ok((frame, event_hash))
}

/// Append one checksummed + `event_codec`-compressed `AcceptedOp` record to `events.log` in O(1).
/// Returns `(end_byte_offset, event_json_sha256)`.
pub(super) fn append_event_frame(root: &Path, canvas: CanvasId, event: &AcceptedOp) -> Result<(u64, String)> {
    let (frame, event_hash) = encode_event_frame(event)?;
    let dir = ensure_canonical_dir(&canvas_dir(root, canvas))?;
    let path = dir.join("events.log");
    let mut file = OpenOptions::new().create(true).append(true).open(&path).map_err(|e| Error::Storage(format!("open events.log: {e}")))?;
    file.write_all(&frame).map_err(|e| Error::Storage(format!("write events.log: {e}")))?;
    file.flush().map_err(|e| Error::Storage(format!("flush events.log: {e}")))?;
    file.sync_data().map_err(|e| Error::Storage(format!("sync events.log: {e}")))?;
    let end_offset = file.metadata().map_err(|e| Error::Storage(format!("stat events.log: {e}")))?.len();
    Ok((end_offset, event_hash))
}

pub(super) fn write_checkpoint_in_dir(dir: &Path, ckpt: &WorldCheckpoint, chain_hash: &str, log_byte_offset: u64) -> Result<()> {
    ckpt.validate().map_err(|e| Error::Invalid(e.to_string()))?;
    if !is_hex64(chain_hash) {
        return Err(Error::Invalid("Invalid local checkpoint chain hash".into()));
    }
    let state_hash = ckpt.state_hash().map_err(|e| Error::Invalid(e.to_string()))?;
    let record = CheckpointRecord { schema: CHECKPOINT_FILE_SCHEMA, chain_hash: chain_hash.to_owned(), state_hash, log_byte_offset, checkpoint: ckpt.clone() };
    let json = serde_json::to_vec(&record).map_err(|_| Error::Invalid("Cannot encode local checkpoint".into()))?;
    if json.len() as u64 > wire::MAX_CHECKPOINT_UNCOMPRESSED_BYTES {
        return Err(Error::Invalid("Local checkpoint exceeds maximum uncompressed size".into()));
    }
    let encoded = encode_event_body(&json).map_err(codec_err)?;
    write_file_atomic(&dir.join("checkpoint.kz1"), &encoded)
}

pub(super) fn write_checkpoint_atomic(root: &Path, canvas: CanvasId, ckpt: &WorldCheckpoint, chain_hash: &str, log_byte_offset: u64) -> Result<()> {
    let dir = ensure_canonical_dir(&canvas_dir(root, canvas))?;
    write_checkpoint_in_dir(&dir, ckpt, chain_hash, log_byte_offset)
}

fn read_checkpoint(root: &Path, canvas: CanvasId) -> Result<CheckpointRecord> {
    let path = checkpoint_path(root, canvas);
    let Some(raw) = read_file_bounded(&path, wire::MAX_CHECKPOINT_UNCOMPRESSED_BYTES)? else {
        return Err(Error::Storage("Local canvas checkpoint.kz1 is missing".into()));
    };
    let max_bytes = usize::try_from(wire::MAX_CHECKPOINT_UNCOMPRESSED_BYTES).unwrap_or(128 * 1024 * 1024);
    let json = decode_event_body(&raw, max_bytes).map_err(codec_err)?;
    let record: CheckpointRecord = serde_json::from_slice(&json).map_err(|_| Error::Storage("Local canvas checkpoint.kz1 is corrupt".into()))?;
    if record.schema != CHECKPOINT_FILE_SCHEMA || !is_hex64(&record.chain_hash) || !is_hex64(&record.state_hash) || record.checkpoint.canvas != canvas {
        return Err(Error::Storage("Local canvas checkpoint metadata mismatch".into()));
    }
    record.checkpoint.validate().map_err(|e| Error::Storage(e.to_string()))?;
    let actual_hash = record.checkpoint.state_hash().map_err(|e| Error::Storage(e.to_string()))?;
    if actual_hash != record.state_hash {
        return Err(Error::Storage("Local canvas checkpoint state checksum mismatch".into()));
    }
    Ok(record)
}

fn contains_magic(haystack: &[u8]) -> bool {
    haystack.windows(EVENT_FRAME_MAGIC.len()).any(|w| w == EVENT_FRAME_MAGIC)
}

fn check_trailing_garbage_is_tail(file: &mut File, cursor: u64, file_len: u64) -> Result<bool> {
    let remaining = file_len.saturating_sub(cursor);
    let max_tail = (MAX_EVENT_BYTES as u64).saturating_add(EVENT_HEADER_LEN as u64);
    if remaining > max_tail {
        return Ok(false);
    }
    let scan_start = cursor.saturating_add(1);
    if scan_start >= file_len {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(scan_start)).map_err(|e| Error::Storage(format!("seek events.log: {e}")))?;
    let to_read = usize::try_from(file_len.saturating_sub(scan_start)).unwrap_or(0);
    let mut tail = vec![0u8; to_read];
    file.read_exact(&mut tail).map_err(|e| Error::Storage(format!("read events.log tail: {e}")))?;
    Ok(!contains_magic(&tail))
}

fn decode_single_frame(payload: &[u8], expected_canvas: CanvasId) -> Result<(AcceptedOp, String)> {
    let json = decode_event_body(payload, MAX_EVENT_BYTES).map_err(codec_err)?;
    let event: AcceptedOp = serde_json::from_slice(&json).map_err(|_| Error::Storage("Invalid JSON in local events.log".into()))?;
    if event.op.canvas != expected_canvas {
        return Err(Error::Storage("Event in local events.log belongs to another canvas".into()));
    }
    event.op.validate().map_err(|e| Error::Storage(e.to_string()))?;
    Ok((event, sha256_hex(&json)))
}

struct FrameScan {
    frames: Vec<(AcceptedOp, String, u64)>,
    last_valid_offset: u64,
    torn_tail: bool,
}

fn scan_event_frames(path: &Path, expected_canvas: CanvasId, start_offset: u64) -> Result<FrameScan> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if start_offset > 0 {
                return Err(Error::Storage("Local canvas events.log is missing while checkpoint expects prior history".into()));
            }
            return Ok(FrameScan { frames: Vec::new(), last_valid_offset: 0, torn_tail: false });
        }
        Err(e) => return Err(Error::Storage(format!("open events.log: {e}"))),
    };
    let file_len = file.metadata().map_err(|e| Error::Storage(format!("stat events.log: {e}")))?.len();
    if start_offset > file_len {
        return Err(Error::Storage("Local events.log start offset past EOF".into()));
    }
    file.seek(SeekFrom::Start(start_offset)).map_err(|e| Error::Storage(format!("seek events.log: {e}")))?;

    let mut cursor = start_offset;
    let mut last_valid_offset = start_offset;
    let mut frames = Vec::new();
    let mut torn_tail = false;
    let mut hdr = [0u8; EVENT_HEADER_LEN];

    while cursor < file_len {
        let remaining = file_len.saturating_sub(cursor);
        if remaining < EVENT_HEADER_LEN as u64 {
            torn_tail = true;
            break;
        }
        file.read_exact(&mut hdr).map_err(|e| Error::Storage(format!("read events.log header: {e}")))?;
        let magic = hdr.get(0..4).unwrap_or(&[]);
        let len_bytes: [u8; 4] = hdr.get(4..8).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]);
        let expected_sha = hdr.get(8..40).unwrap_or(&[]);
        let payload_len = u32::from_le_bytes(len_bytes) as usize;

        if magic != EVENT_FRAME_MAGIC || payload_len == 0 || payload_len > MAX_EVENT_BYTES {
            if check_trailing_garbage_is_tail(&mut file, cursor, file_len)? {
                torn_tail = true;
                break;
            }
            return Err(Error::Storage("Local canvas events.log is corrupt in historical records".into()));
        }

        let Some(frame_end) = cursor.checked_add(EVENT_HEADER_LEN as u64).and_then(|n| n.checked_add(payload_len as u64)) else {
            return Err(Error::Storage("Local canvas events.log offset overflow".into()));
        };
        if frame_end > file_len {
            if check_trailing_garbage_is_tail(&mut file, cursor, file_len)? {
                torn_tail = true;
                break;
            }
            return Err(Error::Storage("Local canvas events.log is corrupt in historical records".into()));
        }

        let mut payload = vec![0u8; payload_len];
        file.read_exact(&mut payload).map_err(|e| Error::Storage(format!("read events.log payload: {e}")))?;
        let actual_sha = frame_checksum(payload_len as u32, &payload);
        let decoded = if actual_sha.as_slice() == expected_sha { decode_single_frame(&payload, expected_canvas).ok() } else { None };
        let Some((event, ev_hash)) = decoded else {
            if frame_end == file_len {
                torn_tail = true;
                break;
            }
            return Err(Error::Storage("Local canvas events.log checksum failed in historical record".into()));
        };

        cursor = frame_end;
        last_valid_offset = frame_end;
        frames.push((event, ev_hash, frame_end));
    }

    Ok(FrameScan { frames, last_valid_offset, torn_tail })
}

fn repair_events_log_tail(path: &Path, valid_len: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).open(path).map_err(|e| Error::Storage(format!("open events.log for tail repair: {e}")))?;
    file.set_len(valid_len).map_err(|e| Error::Storage(format!("truncate torn events.log tail: {e}")))?;
    file.sync_all().map_err(|e| Error::Storage(format!("sync repaired events.log: {e}")))?;
    Ok(())
}

fn apply_frames_to_world(world: &mut WorldState, chain: &mut String, frames: Vec<(AcceptedOp, String, u64)>) -> Result<u64> {
    let mut end_offset = 0u64;
    for (event, ev_hash, offset) in frames {
        if event.revision <= world.revision {
            end_offset = offset;
            continue;
        }
        world.apply(&event).map_err(|e| Error::Storage(format!("replay local events.log rev {}: {e}", event.revision)))?;
        *chain = chain_hash_step(chain, event.revision, &ev_hash);
        end_offset = offset;
    }
    Ok(end_offset)
}

pub(super) fn load_canvas_with_options(root: &Path, canvas: CanvasId, prefer_checkpoint: bool, allow_repair_tail: bool) -> Result<LoadedCanvas> {
    let root = canonicalize_existing_root(root);
    let record = read_checkpoint(&root, canvas)?;
    let log_path = events_log_path(&root, canvas);
    let ckpt_rev = record.checkpoint.revision;

    if record.log_byte_offset > 0 && !log_path.is_file() {
        return Err(Error::Storage("Local canvas events.log is missing while checkpoint expects prior history".into()));
    }

    // Fast path: start from checkpoint + tail when fast-open is requested and checkpoint is substantial.
    if prefer_checkpoint
        && ckpt_rev >= LOCAL_CHECKPOINT_STRIDE
        && let Ok(scan) = scan_event_frames(&log_path, canvas, record.log_byte_offset)
        && scan.frames.first().is_none_or(|(ev, _, _)| ev.revision == ckpt_rev.saturating_add(1))
    {
        if scan.torn_tail && allow_repair_tail {
            repair_events_log_tail(&log_path, scan.last_valid_offset)?;
        }
        let last_valid = scan.last_valid_offset;
        let mut world = WorldState::from_checkpoint(record.checkpoint).map_err(|e| Error::Storage(e.to_string()))?;
        let mut chain = record.chain_hash;
        let _ = apply_frames_to_world(&mut world, &mut chain, scan.frames)?;
        return Ok(LoadedCanvas { world, chain_hash: chain, last_checkpoint_rev: ckpt_rev, log_byte_offset: last_valid });
    }

    // Full replay from revision 0 (default for small canvases & `LoadFullHistory`).
    let scan = scan_event_frames(&log_path, canvas, 0)?;
    if record.log_byte_offset > 0 && scan.last_valid_offset < record.log_byte_offset {
        return Err(Error::Storage("Local canvas events.log is truncated before its checkpoint offset".into()));
    }
    if scan.torn_tail && allow_repair_tail {
        repair_events_log_tail(&log_path, scan.last_valid_offset)?;
    }
    let last_valid = scan.last_valid_offset;

    let ckpt = record.checkpoint;
    if scan.frames.is_empty() && ckpt_rev > 0 {
        let world = WorldState::from_checkpoint(ckpt).map_err(|e| Error::Storage(e.to_string()))?;
        return Ok(LoadedCanvas { world, chain_hash: record.chain_hash, last_checkpoint_rev: ckpt_rev, log_byte_offset: last_valid });
    }

    let mut world = WorldState::with_limits(canvas, ckpt.owner, ckpt.initial_name.clone(), ckpt.limits).map_err(|e| Error::Storage(e.to_string()))?;
    world.import_origin = ckpt.import_origin.clone();
    let mut chain = chain_hash_init(canvas, ckpt.owner, &ckpt.initial_name);
    let _ = apply_frames_to_world(&mut world, &mut chain, scan.frames)?;

    // If `events.log` had fewer revisions than a verified checkpoint (e.g. partial-base import), fall back cleanly.
    if world.revision < ckpt_rev {
        let world = WorldState::from_checkpoint(ckpt).map_err(|e| Error::Storage(e.to_string()))?;
        return Ok(LoadedCanvas { world, chain_hash: record.chain_hash, last_checkpoint_rev: ckpt_rev, log_byte_offset: last_valid });
    }

    Ok(LoadedCanvas { world, chain_hash: chain, last_checkpoint_rev: ckpt_rev, log_byte_offset: last_valid })
}

/// Read-only fast loader for off-thread thumbnail rendering (non-mutating torn-tail tolerance).
pub fn load_canvas_state(root: &Path, canvas: CanvasId) -> Result<WorldState> {
    Ok(load_canvas_with_options(root, canvas, true, false)?.world)
}

/// Read-only full-history loader from revision 0 (non-mutating torn-tail tolerance).
pub fn load_canvas_state_full(root: &Path, canvas: CanvasId) -> Result<WorldState> {
    Ok(load_canvas_with_options(root, canvas, false, false)?.world)
}

/// Initialize a brand-new empty canvas directory atomically via staging dir rename.
pub(super) fn create_empty_canvas_dir(root: &Path, world: &WorldState) -> Result<()> {
    let id = world.canvas.as_str();
    let shard = id.get(..2).unwrap_or("00");
    let shard_dir = ensure_canonical_dir(&root.join("canvases").join(shard))?;
    let dest_dir = shard_dir.join(id);
    let stage_dir = shard_dir.join(unique_temp_name(&format!("create-{id}")));

    let res = (|| -> Result<()> {
        let canonical_stage = ensure_canonical_dir(&stage_dir)?;
        let chain = chain_hash_init(world.canvas, world.owner, world.initial_name());
        write_checkpoint_in_dir(&canonical_stage, &world.to_checkpoint(), &chain, 0)?;
        let log = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(canonical_stage.join("events.log"))
            .map_err(|e| Error::Storage(format!("create events.log: {e}")))?;
        log.sync_all().map_err(|e| Error::Storage(format!("sync events.log: {e}")))?;
        drop(log);
        rename_with_retry(&canonical_stage, &dest_dir).map_err(|e| Error::Storage(format!("publish new local canvas directory: {e}")))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    res
}

/// Write a complete imported/copied canvas atomically into `<root>/canvases/<aa>/<canvas_id>/` via staging dir rename.
pub(super) fn stage_and_publish_imported_canvas(
    root: &Path,
    world: &WorldState,
    view: Option<&ViewerState>,
    blobs: &[(AssetHash, Vec<u8>)],
    thumb: Option<&[u8]>,
) -> Result<()> {
    world.validate().map_err(|e| Error::Invalid(e.to_string()))?;
    world.validate_complete_import().map_err(|e| Error::Invalid(e.to_string()))?;
    if !world.has_full_history() {
        return Err(Error::Invalid("Importing a local canvas requires complete history from revision 0".into()));
    }
    if let Some(t) = thumb
        && (t.is_empty() || t.len() > MAX_THUMB_BYTES)
    {
        return Err(Error::Invalid("Imported local canvas thumbnail exceeds byte limit".into()));
    }

    // Validate full asset inventory against provided blobs before touching disk.
    let expected = world.archive_asset_inventory().map_err(|e| Error::Invalid(e.to_string()))?;
    let mut provided: BTreeMap<AssetHash, &[u8]> = BTreeMap::new();
    for (hash, bytes) in blobs {
        if !expected.contains_key(hash) {
            return Err(Error::Invalid("Unexpected asset blob not referenced by imported canvas".into()));
        }
        if let Some(prev) = provided.get(hash) {
            if *prev != bytes.as_slice() {
                return Err(Error::Invalid("Duplicate imported canvas asset blob disagrees in content".into()));
            }
        } else {
            provided.insert(*hash, bytes.as_slice());
        }
    }
    for (hash, (expected_len, _, _, _)) in &expected {
        let Some(bytes) = provided.get(hash) else {
            return Err(Error::Invalid("Missing required asset blob for imported local canvas".into()));
        };
        if bytes.len() as u64 != *expected_len || bytes.len() as u64 > MAX_FRAME_BYTES || sha256_hex(bytes) != hash.as_str() {
            return Err(Error::Invalid("Imported canvas asset blob failed size or SHA-256 verification".into()));
        }
    }
    if let Some(v) = view {
        v.validate(world.canvas, world.owner, world.revision)?;
    }

    let id = world.canvas.as_str();
    let shard = id.get(..2).unwrap_or("00");
    let shard_dir = ensure_canonical_dir(&root.join("canvases").join(shard))?;
    let dest_dir = shard_dir.join(id);
    let stage_dir = shard_dir.join(unique_temp_name(&format!("import-{id}")));

    let res = (|| -> Result<()> {
        let canonical_stage = ensure_canonical_dir(&stage_dir)?;
        for (hash, bytes) in &provided {
            write_blob_in_dir(&canonical_stage, *hash, bytes, MAX_FRAME_BYTES)?;
        }

        let mut chain = chain_hash_init(world.canvas, world.owner, world.initial_name());
        let mut log_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(canonical_stage.join("events.log"))
            .map_err(|e| Error::Storage(format!("create imported events.log: {e}")))?;
        let mut after = 0u64;
        while after < world.revision {
            let page = world.events_after(after, MAX_EVENT_PAGE).map_err(|e| Error::Invalid(e.to_string()))?;
            if page.is_empty() {
                return Err(Error::Invalid("Imported canvas history has an unexpected gap".into()));
            }
            for event in page {
                let (frame, ev_hash) = encode_event_frame(event)?;
                log_file.write_all(&frame).map_err(|e| Error::Storage(format!("write imported events.log: {e}")))?;
                chain = chain_hash_step(&chain, event.revision, &ev_hash);
                after = event.revision;
            }
        }
        log_file.flush().map_err(|e| Error::Storage(format!("flush imported events.log: {e}")))?;
        log_file.sync_all().map_err(|e| Error::Storage(format!("sync imported events.log: {e}")))?;
        let log_len = log_file.metadata().map_err(|e| Error::Storage(format!("stat imported events.log: {e}")))?.len();
        drop(log_file);

        write_checkpoint_in_dir(&canonical_stage, &world.to_checkpoint(), &chain, log_len)?;

        if let Some(v) = view {
            let view_bytes = encode_viewer(v)?;
            write_file_atomic(&canonical_stage.join("view.json"), &view_bytes)?;
        }
        if let Some(t) = thumb {
            write_file_atomic(&canonical_stage.join("thumb.bin"), t)?;
        }

        rename_with_retry(&canonical_stage, &dest_dir).map_err(|e| Error::Storage(format!("publish imported local canvas directory: {e}")))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_dir_all(&stage_dir);
    }
    res
}

fn encode_viewer(viewer: &ViewerState) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(viewer).map_err(|_| Error::Invalid("Cannot encode viewer state".into()))?;
    if bytes.len() > MAX_VIEWER_BYTES {
        return Err(Error::Invalid("Viewer state exceeds its byte limit".into()));
    }
    Ok(bytes)
}

pub(super) fn save_view_file(root: &Path, canvas: CanvasId, owner: OwnerId, available_revision: u64, viewer: &ViewerState) -> Result<()> {
    viewer.validate(canvas, owner, available_revision)?;
    let bytes = encode_viewer(viewer)?;
    write_file_atomic(&view_path(root, canvas), &bytes)
}

pub(super) fn load_view_file(root: &Path, canvas: CanvasId, owner: OwnerId, available_revision: u64) -> Result<Option<ViewerState>> {
    let Some(bytes) = read_file_bounded(&view_path(root, canvas), MAX_VIEWER_BYTES as u64)? else {
        return Ok(None);
    };
    let viewer: ViewerState = serde_json::from_slice(&bytes).map_err(|_| Error::Storage("Saved local view.json is invalid".into()))?;
    viewer.validate(canvas, owner, available_revision)?;
    Ok(Some(viewer))
}
