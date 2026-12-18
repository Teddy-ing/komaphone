//! Bounded immutable chunks and canonical image verification.
use crate::{
    Error, Result,
    store::{digest, read_u64, sql_int},
};
use image::{ImageDecoder, ImageEncoder, ImageReader};
use photocraft_party::protocol::{CHUNK_BYTES, RpcResponse};
use photocraft_party::room::Room;
use photocraft_party::{
    ANIMATION_HEIGHT, ANIMATION_WIDTH, AssetHash, AssetRef, CORPSE_SEAM_HEIGHT, Error as DomainError, ImageExtent, MAX_ANIMATION_LAYER_BYTES, MAX_ASSET_BYTES,
    MAX_ASSETS, MAX_ASSIGNMENTS, MAX_GUIDE_BYTES, MAX_PROJECT_BYTES, Mode, ParticipantId, RoomId, Submission,
};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

const MAX_ROOM_OBJECTS: u64 = (MAX_ASSIGNMENTS * (MAX_ASSETS + 3)) as u64;
const MAX_STORE_OBJECTS: usize = 262_144;
const MAX_GUIDE_DECODE_ALLOC_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn upload(tx: &Transaction<'_>, key: (RoomId, ParticipantId, AssetHash), payload: (u64, u64, &[u8], bool), now: u64) -> Result<RpcResponse> {
    let (room, actor, hash) = key;
    let (total, offset, bytes, finish) = payload;
    if total == 0 || total > MAX_ASSET_BYTES || bytes.is_empty() || bytes.len() > CHUNK_BYTES {
        return Err(DomainError::Limit("upload chunk").into());
    }
    let end = offset.checked_add(bytes.len() as u64).ok_or(DomainError::Limit("upload offset"))?;
    if end > total || (finish && end != total) {
        return Err(DomainError::Invalid("upload length").into());
    }
    let found: Option<(i64, u64, u64, bool, u64)> = tx
        .query_row(
            "SELECT id,total,received,complete,updated FROM objects WHERE room=?1 AND actor=?2 AND hash=?3",
            params![room.as_str(), actor.as_str(), hash.as_str()],
            |r| Ok((r.get(0)?, read_u64(r, 1)?, read_u64(r, 2)?, r.get(3)?, read_u64(r, 4)?)),
        )
        .optional()?;
    let (id, stored_total, received, complete, _updated) = match found {
        Some(value) => value,
        None => {
            if offset != 0 {
                return Err(DomainError::Conflict.into());
            }
            let (used, count): (u64, u64) =
                tx.query_row("SELECT coalesce(sum(total),0),count(*) FROM objects WHERE room=?1", [room.as_str()], |r| Ok((read_u64(r, 0)?, read_u64(r, 1)?)))?;
            if used.saturating_add(total) > MAX_PROJECT_BYTES || count >= MAX_ROOM_OBJECTS {
                return Err(DomainError::Limit("room objects").into());
            }
            tx.execute(
                "INSERT INTO objects(room,actor,hash,total,received,complete,data,updated) VALUES(?1,?2,?3,?4,0,0,zeroblob(?4),?5)",
                params![room.as_str(), actor.as_str(), hash.as_str(), sql_int(total)?, sql_int(now)?],
            )?;
            (tx.last_insert_rowid(), total, 0, false, now)
        }
    };
    if stored_total != total {
        return Err(DomainError::Conflict.into());
    }
    if received > total {
        return Err(Error::Storage);
    }
    if offset > received {
        return Err(DomainError::Conflict.into());
    }
    let mut blob = tx.blob_open("main", "objects", "data", id, false)?;
    if blob.len() as u64 != total {
        return Err(Error::Storage);
    }
    blob.seek(SeekFrom::Start(offset))?;
    if offset < received || complete {
        if end > received {
            return Err(DomainError::Conflict.into());
        }
        let mut old = vec![0; bytes.len()];
        blob.read_exact(&mut old)?;
        if old != bytes {
            return Err(DomainError::Conflict.into());
        }
    } else {
        blob.write_all(bytes)?;
    }
    drop(blob);
    let next = received.max(end);
    let completed = complete || (finish && next == total);
    if completed && !complete {
        verify_hash(tx, id, hash)?;
    }
    tx.execute("UPDATE objects SET received=?1,complete=?2,updated=?3 WHERE id=?4", params![sql_int(next)?, completed, sql_int(now)?, id])?;
    Ok(RpcResponse::Uploaded { asset: completed.then_some(AssetRef { hash, bytes: total }), next_offset: next })
}
fn verify_hash(tx: &Transaction<'_>, id: i64, expected: AssetHash) -> Result<()> {
    let mut blob = tx.blob_open("main", "objects", "data", id, true)?;
    let mut buffer = [0u8; CHUNK_BYTES];
    let mut hash = Sha256::new();
    loop {
        let n = blob.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(buffer.get(..n).ok_or(Error::Invalid("chunk read"))?);
    }
    if format!("{:x}", hash.finalize()) != expected.as_str() {
        return Err(DomainError::Invalid("asset checksum").into());
    }
    Ok(())
}
fn object_id(tx: &Transaction<'_>, room: RoomId, hash: AssetHash) -> Result<(i64, u64)> {
    let (id, total, length): (i64, u64, u64) = tx
        .query_row("SELECT id,total,length(data) FROM objects WHERE room=?1 AND hash=?2 AND complete=1 LIMIT 1", params![room.as_str(), hash.as_str()], |r| {
            Ok((r.get(0)?, read_u64(r, 1)?, read_u64(r, 2)?))
        })
        .optional()?
        .ok_or(DomainError::Invalid("missing complete asset"))?;
    if total == 0 || total > MAX_ASSET_BYTES || total != length {
        return Err(Error::Storage);
    }
    Ok((id, total))
}
pub(crate) fn verify_store(tx: &Transaction<'_>) -> Result<()> {
    let mut query = tx.prepare("SELECT id,substr(hash,1,65),total,received,complete,length(data) FROM objects LIMIT 262145")?;
    let rows =
        query.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, read_u64(r, 2)?, read_u64(r, 3)?, r.get::<_, bool>(4)?, read_u64(r, 5)?)))?;
    for (index, row) in rows.enumerate() {
        if index >= MAX_STORE_OBJECTS {
            return Err(DomainError::Limit("stored objects").into());
        }
        let (id, hash, total, received, complete, length) = row?;
        if total == 0 || total > MAX_ASSET_BYTES || total != length || received > total || complete && received != total {
            return Err(Error::Storage);
        }
        let hash = AssetHash::new(&hash)?;
        if complete {
            verify_hash(tx, id, hash)?;
        }
    }
    Ok(())
}

/// A checksum-valid object table is insufficient if an accepted checkpoint was
/// removed. Frozen transfer manifests are deliberately excluded: they may still
/// be waiting for upload and are not accepted submissions.
pub(crate) fn verify_room_dependencies(tx: &Transaction<'_>, room: &Room) -> Result<()> {
    for asset in room.submitted_assets().chain(room.active_guide_assets()).chain(room.active_layer_assets()) {
        let (_, bytes) = object_id(tx, room.id(), asset.hash)?;
        if bytes != asset.bytes {
            return Err(Error::Storage);
        }
    }
    Ok(())
}
pub(crate) fn fetch(tx: &Transaction<'_>, room: RoomId, hash: AssetHash, offset: u64) -> Result<RpcResponse> {
    let (id, total) = object_id(tx, room, hash)?;
    if offset >= total {
        return Err(DomainError::Invalid("fetch offset").into());
    }
    let mut blob = tx.blob_open("main", "objects", "data", id, true)?;
    blob.seek(SeekFrom::Start(offset))?;
    let size = usize::try_from((total - offset).min(CHUNK_BYTES as u64)).map_err(|_| Error::Invalid("fetch size"))?;
    let mut bytes = vec![0; size];
    blob.read_exact(&mut bytes)?;
    Ok(RpcResponse::AssetChunk { bytes, total })
}
fn load(tx: &Transaction<'_>, room: RoomId, asset: AssetRef) -> Result<Vec<u8>> {
    asset.validate()?;
    let (id, total) = object_id(tx, room, asset.hash)?;
    if total != asset.bytes {
        return Err(DomainError::Invalid("asset length").into());
    }
    let mut blob = tx.blob_open("main", "objects", "data", id, true)?;
    // Length came from a verified bounded upload, not an unchecked remote allocation.
    let mut bytes = vec![0; usize::try_from(total).map_err(|_| Error::Invalid("object length"))?];
    blob.read_exact(&mut bytes)?;
    if digest(&bytes) != asset.hash.as_str() {
        return Err(DomainError::Invalid("stored asset checksum").into());
    }
    Ok(bytes)
}
fn decode_checkpoint(bytes: &[u8]) -> Result<photocraft_doc::Document> {
    let options = photocraft_format::LoadOptions {
        // Match the local draft store's verified reopen budget, so a locally
        // acknowledged native checkpoint remains admissible at submission.
        max_manifest_bytes: 8 * 1024 * 1024,
        max_blob_bytes: MAX_ASSET_BYTES as usize,
        max_total_bytes: MAX_PROJECT_BYTES,
        max_canvas_side: photocraft_party::MAX_IMAGE_SIDE,
        max_canvas_pixels: photocraft_party::MAX_IMAGE_PIXELS,
        preserve_ids: true,
    };
    photocraft_format::load_from_bytes_with(bytes, &options).map_err(|_| DomainError::Invalid("native checkpoint; preserve the local original").into())
}
/// Verify every referenced object plus authoritative CPU-rendered final pixels and derived seam.
/// There is no remotely callable derivative-registration or grant-by-hash operation.
pub(crate) fn validate_submission(tx: &Transaction<'_>, room: &Room, submission: &Submission) -> Result<()> {
    submission.validate()?;
    for asset in &submission.assets {
        let (_, length) = object_id(tx, room.id(), asset.hash)?;
        if length != asset.bytes {
            return Err(DomainError::Invalid("asset length").into());
        }
        let owns: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE room=?1 AND actor=?2 AND hash=?3 AND complete=1)",
            params![room.id().as_str(), submission.author.as_str(), asset.hash.as_str()],
            |r| r.get(0),
        )?;
        if !owns && !room.can_fetch(submission.author, asset.hash) {
            return Err(DomainError::Unauthorized.into());
        }
    }
    let checkpoint = load(tx, room.id(), submission.checkpoint.asset)?;
    let doc = decode_checkpoint(&checkpoint)?;
    let mode = room.view(submission.author)?.mode;
    let expected = submission.resolved_extent(mode)?;
    let (width, height) = (expected.width, expected.height);
    if doc.size.width != width || doc.size.height != height {
        return Err(DomainError::Invalid("party checkpoint dimensions").into());
    }
    if submission.replay.baseline.asset != submission.checkpoint.asset {
        let baseline = load(tx, room.id(), submission.replay.baseline.asset)?;
        let baseline = decode_checkpoint(&baseline)?;
        mode.validate_extent(ImageExtent { width: baseline.size.width, height: baseline.size.height })?;
    }
    validate_replay(tx, room, submission, mode)?;
    let mut rendered = photocraft_compose::flatten(&doc);
    photocraft_party::canonical_color::to_srgb(&doc, &mut rendered.px)
        .map_err(|_| DomainError::Invalid("checkpoint color profile; preserve the local original"))?;
    let rendered = rendered.to_rgba8();
    let uploaded = load(tx, room.id(), submission.image)?;
    // Comparing our own canonical encoding proves exact pixels and excludes metadata/trailing
    // payloads, without invoking a second decoder on attacker-controlled PNG metadata.
    if encode_png(width, height, &rendered.pixels)? != uploaded {
        return Err(DomainError::Invalid("image must use canonical metadata-free PNG encoding").into());
    }
    if let Some(seam) = submission.seam {
        let seam_bytes = load(tx, room.id(), seam)?;
        let top_rows = height.checked_sub(CORPSE_SEAM_HEIGHT).ok_or(Error::Invalid("seam offset"))?;
        let start = usize::try_from(u64::from(top_rows) * u64::from(width) * 4).map_err(|_| Error::Invalid("seam offset"))?;
        let expected = rendered.pixels.get(start..).ok_or(Error::Invalid("seam bounds"))?;
        if encode_png(width, CORPSE_SEAM_HEIGHT, expected)? != seam_bytes {
            return Err(DomainError::Invalid("seam must use canonical metadata-free PNG encoding").into());
        }
    }
    if let Some(guide) = submission.guide {
        validate_animation_png(tx, room.id(), submission.author, guide, false, None, &GUIDE_PNG_SPEC)?;
    }
    let verified_image = (width == ANIMATION_WIDTH && height == ANIMATION_HEIGHT).then_some(submission.image.hash);
    if let Some(background) = submission.background {
        let inherited =
            room.can_fetch(submission.author, background.hash) && room.inherited_background_for_assignment(submission.assignment) == Some(background);
        validate_animation_png(tx, room.id(), submission.author, background, inherited, verified_image, &BACKGROUND_PNG_SPEC)?;
    }
    if let Some(foreground) = submission.foreground {
        validate_animation_png(tx, room.id(), submission.author, foreground, false, verified_image, &FOREGROUND_PNG_SPEC)?;
    }
    Ok(())
}
struct LayerPngSpec {
    max_bytes: u64,
    limit_err: &'static str,
    dim_err: &'static str,
    enc_err: &'static str,
}
const GUIDE_PNG_SPEC: LayerPngSpec = LayerPngSpec {
    max_bytes: MAX_GUIDE_BYTES,
    limit_err: "guide asset bytes",
    dim_err: "guide dimensions or color type",
    enc_err: "guide must use canonical metadata-free PNG encoding",
};
const BACKGROUND_PNG_SPEC: LayerPngSpec = LayerPngSpec {
    max_bytes: MAX_ANIMATION_LAYER_BYTES,
    limit_err: "background asset bytes",
    dim_err: "background dimensions or color type",
    enc_err: "background must use canonical metadata-free PNG encoding",
};
const FOREGROUND_PNG_SPEC: LayerPngSpec = LayerPngSpec {
    max_bytes: MAX_ANIMATION_LAYER_BYTES,
    limit_err: "foreground asset bytes",
    dim_err: "foreground dimensions or color type",
    enc_err: "foreground must use canonical metadata-free PNG encoding",
};
fn validate_animation_png(
    tx: &Transaction<'_>,
    room: RoomId,
    author: ParticipantId,
    asset: AssetRef,
    allow_inherited: bool,
    verified_image: Option<AssetHash>,
    spec: &LayerPngSpec,
) -> Result<()> {
    if asset.bytes == 0 || asset.bytes > spec.max_bytes {
        return Err(DomainError::Limit(spec.limit_err).into());
    }
    let (_, length) = object_id(tx, room, asset.hash)?;
    if length != asset.bytes {
        return Err(DomainError::Invalid("asset length").into());
    }
    let owns: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE room=?1 AND actor=?2 AND hash=?3 AND complete=1 AND total=?4)",
        params![room.as_str(), author.as_str(), asset.hash.as_str(), sql_int(asset.bytes)?],
        |r| r.get(0),
    )?;
    if !owns && !allow_inherited {
        return Err(DomainError::Unauthorized.into());
    }
    // `submission.image` was already verified to be canonical `1536×1024` RGBA8 PNG above.
    if verified_image == Some(asset.hash) {
        return Ok(());
    }
    let uploaded = load(tx, room, asset)?;
    let mut reader = ImageReader::with_format(Cursor::new(&uploaded), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(ANIMATION_WIDTH);
    limits.max_image_height = Some(ANIMATION_HEIGHT);
    limits.max_alloc = Some(MAX_GUIDE_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| DomainError::Invalid(spec.enc_err))?;
    if decoder.dimensions() != (ANIMATION_WIDTH, ANIMATION_HEIGHT) || decoder.color_type() != image::ColorType::Rgba8 {
        return Err(DomainError::Invalid(spec.dim_err).into());
    }
    let decoded = image::DynamicImage::from_decoder(decoder).map_err(|_| DomainError::Invalid(spec.enc_err))?.into_rgba8().into_raw();
    if encode_png(ANIMATION_WIDTH, ANIMATION_HEIGHT, &decoded)? != uploaded {
        return Err(DomainError::Invalid(spec.enc_err).into());
    }
    Ok(())
}
fn validate_replay(tx: &Transaction<'_>, room: &Room, submission: &Submission, mode: Mode) -> Result<()> {
    let Some(manifest) = submission.replay.manifest else {
        if submission.replay.event_count != 0 || submission.revision != 1 || submission.replay.baseline != submission.checkpoint {
            return Err(DomainError::Invalid("complete replay package is required").into());
        }
        return Ok(());
    };
    let bytes = load(tx, room.id(), manifest)?;
    let replay = photocraft_party::replay_artifact::ReplayArtifact::decode(&bytes, submission)?;
    let mut checked = std::collections::BTreeSet::new();
    let mut wanted = std::collections::BTreeMap::new();
    for checkpoint in replay.checkpoints() {
        if let Some(previous) = wanted.insert(checkpoint.hash, checkpoint.bytes)
            && previous != checkpoint.bytes
        {
            return Err(DomainError::Invalid("replay checkpoint length conflict").into());
        }
    }
    let mut packs = std::collections::BTreeSet::new();
    for pack in &replay.packs {
        if !packs.insert(pack.hash) {
            return Err(DomainError::Invalid("duplicate replay pack").into());
        }
        let bytes = load(tx, room.id(), *pack)?;
        for (checkpoint, bytes) in photocraft_party::replay_artifact::unpack_checkpoints(&bytes)? {
            if wanted.get(&checkpoint.hash) != Some(&checkpoint.bytes) || !checked.insert(checkpoint.hash) {
                return Err(DomainError::Invalid("duplicate or unrelated packed checkpoint").into());
            }
            validate_checkpoint_dimensions(bytes, mode)?;
        }
    }
    for checkpoint in replay.checkpoints() {
        if !checked.insert(checkpoint.hash) {
            continue;
        }
        if !submission.assets.contains(&checkpoint) {
            return Err(DomainError::Invalid("missing packed checkpoint").into());
        }
        let bytes = load(tx, room.id(), checkpoint)?;
        validate_checkpoint_dimensions(&bytes, mode)?;
    }
    Ok(())
}
fn validate_checkpoint_dimensions(bytes: &[u8], mode: Mode) -> Result<()> {
    let document = decode_checkpoint(bytes)?;
    mode.validate_extent(ImageExtent { width: document.size.width, height: document.size.height })?;
    Ok(())
}

/// Shared deterministic PNG encoding for service fixtures and native submission preparation.
pub fn encode_png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>> {
    photocraft_party::ImageExtent { width, height }.decoded_bytes(4)?;
    if pixels.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return Err(Error::Invalid("PNG pixel length"));
    }
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(pixels, width, height, image::ExtendedColorType::Rgba8)
        .map_err(|_| Error::Invalid("PNG encoding"))?;
    Ok(bytes)
}
