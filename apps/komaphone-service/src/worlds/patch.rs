//! Schema 8 shared layers, bounded chunked raster patch upload staging,
//! PNG color-type/dimension validation, and per-canvas blob authorization.
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

use image::{ImageDecoder, ImageReader};
use photocraft_party::Error as Domain;
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::{
    DeviceId, LAYER_COUNT, MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, PatchAssetRole, RasterPatch, WorldLayer, default_layer_order,
    default_world_layers, is_default_layer_order, is_default_world_layers, validate_layer_order,
};
use photocraft_scene::world_protocol::{self as wire, Response};
use photocraft_scene::{CanvasId, OwnerId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{grant, media};
use crate::store::{digest, read_u64, sql_int};
use crate::{Error, Result};

const STAGING_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MAX_STAGING_PER_DEVICE: u64 = 64;
const MAX_STAGING_PER_CANVAS: u64 = 256;
const MAX_STAGING_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LAYERS_JSON_BYTES: usize = 4096;
const MAX_LAYER_ORDER_JSON_BYTES: usize = 256;

pub(super) const TABLES: &str = "
CREATE TABLE world_layers_state(
    canvas TEXT PRIMARY KEY REFERENCES worlds(id),
    layers_revision INTEGER NOT NULL CHECK(layers_revision >= 0),
    layers_json BLOB NOT NULL,
    layer_order_json BLOB NOT NULL,
    patch_count INTEGER NOT NULL CHECK(patch_count >= 0)
);
CREATE TABLE world_object_layers(
    canvas TEXT NOT NULL REFERENCES worlds(id),
    kind INTEGER NOT NULL CHECK(kind IN (0, 1)),
    id TEXT NOT NULL,
    layer INTEGER NOT NULL CHECK(layer >= 0 AND layer < 8),
    PRIMARY KEY(canvas, kind, id)
);
CREATE TABLE world_patches_idx(
    canvas TEXT NOT NULL REFERENCES worlds(id),
    patch TEXT NOT NULL,
    owner TEXT NOT NULL,
    device TEXT NOT NULL,
    layer INTEGER NOT NULL CHECK(layer >= 0 AND layer < 8),
    visible INTEGER NOT NULL CHECK(visible IN (0, 1)),
    created_revision INTEGER NOT NULL CHECK(created_revision > 0),
    changed_revision INTEGER NOT NULL CHECK(changed_revision >= created_revision),
    PRIMARY KEY(canvas, patch)
);
CREATE TABLE world_patch_staging(
    canvas TEXT NOT NULL REFERENCES worlds(id),
    profile TEXT NOT NULL REFERENCES identity_profiles(profile),
    device TEXT NOT NULL REFERENCES identity_devices(device),
    hash TEXT NOT NULL,
    total_bytes INTEGER NOT NULL CHECK(total_bytes > 0),
    received_bytes INTEGER NOT NULL CHECK(received_bytes >= 0 AND received_bytes <= total_bytes),
    updated_ms INTEGER NOT NULL CHECK(updated_ms >= 0),
    data BLOB NOT NULL,
    PRIMARY KEY(canvas, device, hash)
);
CREATE TABLE world_canvas_blobs(
    canvas TEXT NOT NULL REFERENCES worlds(id),
    hash TEXT NOT NULL,
    byte_len INTEGER NOT NULL CHECK(byte_len > 0),
    width INTEGER NOT NULL CHECK(width > 0),
    height INTEGER NOT NULL CHECK(height > 0),
    color_type INTEGER NOT NULL CHECK(color_type IN (0, 1)),
    PRIMARY KEY(canvas, hash)
);
";

pub(super) const TABLE_NAMES: &[&str] = &["world_layers_state", "world_object_layers", "world_patches_idx", "world_patch_staging", "world_canvas_blobs"];

pub(super) const OBJECT_KIND_STROKE: i64 = 0;
pub(super) const OBJECT_KIND_MEDIA: i64 = 1;

fn role_code(role: PatchAssetRole) -> i64 {
    match role {
        PatchAssetRole::Rgba8 => 0,
        PatchAssetRole::Gray8 => 1,
    }
}

fn role_from_code(code: i64) -> Result<PatchAssetRole> {
    match code {
        0 => Ok(PatchAssetRole::Rgba8),
        1 => Ok(PatchAssetRole::Gray8),
        _ => Err(Error::Storage),
    }
}

pub(super) fn tables_exist(db: &Connection) -> Result<bool> {
    let count: u32 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('world_layers_state','world_object_layers','world_patches_idx','world_patch_staging','world_canvas_blobs')",
        [],
        |r| r.get(0),
    )?;
    Ok(count == 5)
}

/// Strictly decode and validate a patch PNG under bounded dimensions (`1..=2048`)
/// and memory (`<= 32 MiB`). Accepts only `RGBA8` (`<= 4 MiB`) and `Gray8`/`L8` (`<= 2 MiB`).
pub(super) fn inspect_and_decode_patch_png(bytes: &[u8]) -> Result<(u32, u32, PatchAssetRole)> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_RGBA_BYTES {
        return Err(Domain::Limit("patch PNG bytes").into());
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PATCH_SIDE);
    limits.max_image_height = Some(MAX_PATCH_SIDE);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(|_| Error::Invalid("patch PNG image"))?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || w > MAX_PATCH_SIDE || h > MAX_PATCH_SIDE {
        return Err(Error::Invalid("patch PNG dimensions"));
    }
    let role = match decoder.color_type() {
        image::ColorType::Rgba8 => PatchAssetRole::Rgba8,
        image::ColorType::L8 => PatchAssetRole::Gray8,
        _ => return Err(Error::Invalid("patch PNG color type must be RGBA8 or Gray8")),
    };
    let max_bytes = match role {
        PatchAssetRole::Rgba8 => MAX_PATCH_RGBA_BYTES,
        PatchAssetRole::Gray8 => MAX_PATCH_MASK_BYTES,
    };
    if bytes.len() as u64 > max_bytes {
        return Err(Domain::Limit("patch PNG bytes").into());
    }
    let decoded = image::DynamicImage::from_decoder(decoder).map_err(|_| Error::Invalid("patch PNG decode"))?;
    if decoded.width() != w || decoded.height() != h {
        return Err(Error::Invalid("patch PNG dimensions"));
    }
    Ok((w, h, role))
}

pub(super) fn verify_patch_png(bytes: &[u8], expected_dims: (u32, u32), expected_role: PatchAssetRole) -> Result<()> {
    let (w, h, role) = inspect_and_decode_patch_png(bytes)?;
    if (w, h) != expected_dims || role != expected_role {
        return Err(Error::Invalid("patch PNG dimensions or color type mismatch"));
    }
    Ok(())
}

pub(super) fn record_canvas_blob(
    db: &Connection,
    canvas: CanvasId,
    hash: AssetHash,
    byte_len: u64,
    width: u32,
    height: u32,
    role: PatchAssetRole,
) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO world_canvas_blobs(canvas,hash,byte_len,width,height,color_type) VALUES(?1,?2,?3,?4,?5,?6)",
        params![canvas.as_str(), hash.as_str(), sql_int(byte_len)?, i64::from(width), i64::from(height), role_code(role)],
    )?;
    Ok(())
}

/// Persisted layer/patch summary for O(1) authorization and CAS on `world_schema >= 8`.
pub(super) struct LayersStateRow {
    pub(super) layers_revision: u64,
    pub(super) layers: [WorldLayer; LAYER_COUNT],
    pub(super) layer_order: [u8; LAYER_COUNT],
    pub(super) patch_count: u64,
}

impl Default for LayersStateRow {
    fn default() -> Self {
        Self { layers_revision: 0, layers: default_world_layers(), layer_order: default_layer_order(), patch_count: 0 }
    }
}

pub(super) fn load_layers_state(db: &Connection, canvas: CanvasId) -> Result<LayersStateRow> {
    if !tables_exist(db)? {
        return Ok(LayersStateRow::default());
    }
    let row: Option<(u64, Vec<u8>, Vec<u8>, u64)> = db
        .query_row(
            "SELECT layers_revision,substr(CAST(layers_json AS BLOB),1,?2),substr(CAST(layer_order_json AS BLOB),1,?3),patch_count \
             FROM world_layers_state WHERE canvas=?1",
            params![canvas.as_str(), (MAX_LAYERS_JSON_BYTES + 1) as i64, (MAX_LAYER_ORDER_JSON_BYTES + 1) as i64],
            |r| Ok((read_u64(r, 0)?, r.get(1)?, r.get(2)?, read_u64(r, 3)?)),
        )
        .optional()?;
    let Some((layers_revision, layers_json, order_json, patch_count)) = row else {
        return Ok(LayersStateRow::default());
    };
    if layers_json.len() > MAX_LAYERS_JSON_BYTES || order_json.len() > MAX_LAYER_ORDER_JSON_BYTES {
        return Err(Error::Storage);
    }
    let layers: [WorldLayer; LAYER_COUNT] = serde_json::from_slice(&layers_json).map_err(|_| Error::Storage)?;
    let layer_order: [u8; LAYER_COUNT] = serde_json::from_slice(&order_json).map_err(|_| Error::Storage)?;
    for (idx, layer) in layers.iter().enumerate() {
        layer.validate(idx as u8).map_err(|_| Error::Storage)?;
    }
    validate_layer_order(&layer_order).map_err(|_| Error::Storage)?;
    Ok(LayersStateRow { layers_revision, layers, layer_order, patch_count })
}

pub(super) fn save_layers_state(db: &Connection, canvas: CanvasId, state: &LayersStateRow) -> Result<()> {
    if state.layers_revision == 0 && state.patch_count == 0 && is_default_world_layers(&state.layers) && is_default_layer_order(&state.layer_order) {
        return Ok(());
    }
    let layers_json = serde_json::to_vec(&state.layers)?;
    let order_json = serde_json::to_vec(&state.layer_order)?;
    if layers_json.len() > MAX_LAYERS_JSON_BYTES || order_json.len() > MAX_LAYER_ORDER_JSON_BYTES {
        return Err(Error::Storage);
    }
    db.execute(
        "INSERT INTO world_layers_state(canvas,layers_revision,layers_json,layer_order_json,patch_count) VALUES(?1,?2,?3,?4,?5) \
         ON CONFLICT(canvas) DO UPDATE SET \
             layers_revision=excluded.layers_revision,\
             layers_json=excluded.layers_json,\
             layer_order_json=excluded.layer_order_json,\
             patch_count=excluded.patch_count",
        params![canvas.as_str(), sql_int(state.layers_revision)?, layers_json, order_json, sql_int(state.patch_count)?],
    )?;
    Ok(())
}

pub(super) fn object_layer(db: &Connection, canvas: CanvasId, kind: i64, object_id: &str) -> Result<u8> {
    if !tables_exist(db)? {
        return Ok(0);
    }
    let found: Option<u8> = db
        .query_row("SELECT layer FROM world_object_layers WHERE canvas=?1 AND kind=?2 AND id=?3", params![canvas.as_str(), kind, object_id], |r| r.get(0))
        .optional()?;
    let layer = found.unwrap_or(0);
    if usize::from(layer) >= LAYER_COUNT {
        return Err(Error::Storage);
    }
    Ok(layer)
}

pub(super) fn record_object_layer(db: &Connection, canvas: CanvasId, kind: i64, object_id: &str, layer: u8) -> Result<()> {
    if layer == 0 {
        return Ok(());
    }
    if usize::from(layer) >= LAYER_COUNT {
        return Err(Error::Invalid("object layer"));
    }
    db.execute("INSERT INTO world_object_layers(canvas,kind,id,layer) VALUES(?1,?2,?3,?4)", params![canvas.as_str(), kind, object_id, i64::from(layer)])?;
    Ok(())
}

/// Verify that every blob referenced by `patch` exists in `world_blobs` for `canvas`,
/// matches `byte_len`, and matches exact PNG `(pixel_w, pixel_h)` + required `PatchAssetRole`.
pub(super) fn authorize_patch_assets(db: &Connection, canvas: CanvasId, patch: &RasterPatch) -> Result<()> {
    for (asset_hash, expected_len, expected_role) in patch.typed_assets() {
        let meta: Option<(u64, u32, u32, i64)> = db
            .query_row(
                "SELECT byte_len,width,height,color_type FROM world_canvas_blobs WHERE canvas=?1 AND hash=?2",
                params![canvas.as_str(), asset_hash.as_str()],
                |r| Ok((read_u64(r, 0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        if let Some((byte_len, width, height, color_code)) = meta {
            let role = role_from_code(color_code)?;
            if byte_len != expected_len || width != patch.pixel_w || height != patch.pixel_h || role != expected_role {
                return Err(Error::Invalid("patch asset metadata mismatch"));
            }
            let blob_total: Option<u64> = db
                .query_row("SELECT total FROM world_blobs WHERE canvas=?1 AND hash=?2", params![canvas.as_str(), asset_hash.as_str()], |r| read_u64(r, 0))
                .optional()?;
            if blob_total != Some(expected_len) {
                return Err(Error::Storage);
            }
        } else {
            // Allow reusing an already-authorized blob on THIS exact canvas (never cross-canvas)
            // after verifying exact bytes, dimensions, and PNG color type.
            let exists_here: bool =
                db.query_row("SELECT EXISTS(SELECT 1 FROM world_blobs WHERE canvas=?1 AND hash=?2)", params![canvas.as_str(), asset_hash.as_str()], |r| {
                    r.get(0)
                })?;
            if !exists_here {
                return Err(Error::Invalid("patch asset missing or unauthorized for canvas"));
            }
            let bytes = media::read_blob(db, canvas, asset_hash, Some(expected_len))?;
            verify_patch_png(&bytes, (patch.pixel_w, patch.pixel_h), expected_role)?;
            record_canvas_blob(db, canvas, asset_hash, expected_len, patch.pixel_w, patch.pixel_h, expected_role)?;
        }
    }
    Ok(())
}

/// Bounded chunked patch PNG upload handler (`Action::UploadPatchChunk`).
/// Never leaks cross-canvas blob existence: blobs already present on another canvas
/// still require full verified upload before granting access to `canvas`.
#[allow(clippy::too_many_arguments)]
pub(super) fn upload_chunk(
    tx: &Transaction<'_>,
    profile: OwnerId,
    device: DeviceId,
    canvas: CanvasId,
    hash: AssetHash,
    total_bytes: u64,
    offset: u64,
    bytes: &[u8],
    now: u64,
) -> Result<Response> {
    grant(tx, canvas, profile)?;
    if total_bytes == 0
        || total_bytes > MAX_PATCH_RGBA_BYTES
        || bytes.is_empty()
        || bytes.len() > wire::MAX_MEDIA_CHUNK_BYTES
        || offset.checked_add(bytes.len() as u64).is_none_or(|end| end > total_bytes)
    {
        return Err(Domain::Limit("patch upload chunk bounds").into());
    }

    // If THIS canvas already verified and authorized this exact blob, allow idempotent retry
    // only when the supplied chunk matches the already-authorized bytes on THIS canvas.
    let existing_authorized: Option<u64> = tx
        .query_row("SELECT byte_len FROM world_canvas_blobs WHERE canvas=?1 AND hash=?2", params![canvas.as_str(), hash.as_str()], |r| read_u64(r, 0))
        .optional()?;
    if let Some(stored_total) = existing_authorized {
        if stored_total != total_bytes {
            return Err(Domain::Conflict.into());
        }
        let prior: Option<Vec<u8>> = tx
            .query_row(
                "SELECT substr(CAST(data AS BLOB),?3,?4) FROM world_blobs WHERE canvas=?1 AND hash=?2",
                params![canvas.as_str(), hash.as_str(), sql_int(offset + 1)?, sql_int(bytes.len() as u64)?],
                |r| r.get(0),
            )
            .optional()?;
        if prior.as_deref() != Some(bytes) {
            return Err(Domain::Conflict.into());
        }
        return Ok(Response::PatchChunk { complete: true, received_bytes: total_bytes });
    }

    // Check existing staging row for `(canvas, device, hash)`.
    let staged: Option<(i64, String, u64, u64, u64)> = tx
        .query_row(
            "SELECT rowid,CAST(substr(CAST(profile AS BLOB),1,33) AS TEXT),total_bytes,received_bytes,updated_ms \
             FROM world_patch_staging WHERE canvas=?1 AND device=?2 AND hash=?3",
            params![canvas.as_str(), device.as_str(), hash.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, read_u64(r, 2)?, read_u64(r, 3)?, read_u64(r, 4)?)),
        )
        .optional()?;

    let staged = if let Some((rowid, row_profile, staged_total, received, updated_ms)) = staged {
        if now.saturating_sub(updated_ms) >= STAGING_TTL_MS {
            tx.execute("DELETE FROM world_patch_staging WHERE rowid=?1", [rowid])?;
            None
        } else {
            Some((rowid, row_profile, staged_total, received))
        }
    } else {
        None
    };

    if let Some((rowid, row_profile, staged_total, received)) = staged {
        if row_profile != profile.as_str() {
            return Err(Domain::Unauthorized.into());
        }
        if staged_total != total_bytes {
            return Err(Domain::Conflict.into());
        }
        let end = offset.checked_add(bytes.len() as u64).filter(|e| *e <= total_bytes).ok_or(Error::Invalid("patch chunk bounds"))?;
        if offset > received || (offset < received && end > received) {
            return Err(Domain::Conflict.into());
        }
        if offset < received {
            let mut blob = tx.blob_open("main", "world_patch_staging", "data", rowid, true)?;
            if blob.len() as u64 != total_bytes {
                return Err(Error::Storage);
            }
            blob.seek(SeekFrom::Start(offset))?;
            let mut prior = vec![0_u8; bytes.len()];
            blob.read_exact(&mut prior)?;
            if prior != bytes {
                return Err(Domain::Conflict.into());
            }
            return Ok(Response::PatchChunk { complete: false, received_bytes: received });
        }
        {
            let mut blob = tx.blob_open("main", "world_patch_staging", "data", rowid, false)?;
            if blob.len() as u64 != total_bytes {
                return Err(Error::Storage);
            }
            blob.seek(SeekFrom::Start(offset))?;
            blob.write_all(bytes)?;
        }
        if end < total_bytes {
            tx.execute("UPDATE world_patch_staging SET received_bytes=?2,updated_ms=?3 WHERE rowid=?1", params![rowid, sql_int(end)?, sql_int(now)?])?;
            return Ok(Response::PatchChunk { complete: false, received_bytes: end });
        }
        let full: Vec<u8> = tx.query_row(
            "SELECT substr(CAST(data AS BLOB),1,?2) FROM world_patch_staging WHERE rowid=?1",
            params![rowid, sql_int(MAX_PATCH_RGBA_BYTES + 1)?],
            |r| r.get(0),
        )?;
        if full.len() as u64 != total_bytes || digest(&full) != hash.as_str() {
            return Err(Error::Invalid("patch PNG checksum or byte length mismatch"));
        }
        let (w, h, role) = inspect_and_decode_patch_png(&full)?;
        media::store_blobs(tx, canvas, &BTreeMap::from([(hash, full)]))?;
        record_canvas_blob(tx, canvas, hash, total_bytes, w, h, role)?;
        tx.execute("DELETE FROM world_patch_staging WHERE rowid=?1", [rowid])?;
        return Ok(Response::PatchChunk { complete: true, received_bytes: total_bytes });
    }

    // Fresh upload must begin at offset 0.
    if offset != 0 {
        return Err(Domain::Conflict.into());
    }
    let cutoff = now.saturating_sub(STAGING_TTL_MS);
    tx.execute("DELETE FROM world_patch_staging WHERE updated_ms <= ?1", [sql_int(cutoff)?])?;

    // Single-chunk fast path (<= 32 KiB PNG).
    if bytes.len() as u64 == total_bytes {
        if digest(bytes) != hash.as_str() {
            return Err(Error::Invalid("patch PNG checksum mismatch"));
        }
        let (w, h, role) = inspect_and_decode_patch_png(bytes)?;
        media::store_blobs(tx, canvas, &BTreeMap::from([(hash, bytes.to_vec())]))?;
        record_canvas_blob(tx, canvas, hash, total_bytes, w, h, role)?;
        return Ok(Response::PatchChunk { complete: true, received_bytes: total_bytes });
    }

    // Multi-chunk upload: enforce per-device, per-canvas, and global staging caps.
    let (dev_count, canvas_count, global_bytes): (u64, u64, u64) = tx.query_row(
        "SELECT (SELECT count(*) FROM world_patch_staging WHERE canvas=?1 AND device=?2),\
                (SELECT count(*) FROM world_patch_staging WHERE canvas=?1),\
                (SELECT coalesce(sum(total_bytes),0) FROM world_patch_staging)",
        params![canvas.as_str(), device.as_str()],
        |r| Ok((read_u64(r, 0)?, read_u64(r, 1)?, read_u64(r, 2)?)),
    )?;
    if dev_count >= MAX_STAGING_PER_DEVICE || canvas_count >= MAX_STAGING_PER_CANVAS || global_bytes.saturating_add(total_bytes) > MAX_STAGING_TOTAL_BYTES {
        return Err(Domain::Limit("active patch upload staging capacity").into());
    }
    tx.execute(
        "INSERT INTO world_patch_staging(canvas,profile,device,hash,total_bytes,received_bytes,updated_ms,data) \
         VALUES(?1,?2,?3,?4,?5,?6,?7,zeroblob(?5))",
        params![canvas.as_str(), profile.as_str(), device.as_str(), hash.as_str(), sql_int(total_bytes)?, sql_int(bytes.len() as u64)?, sql_int(now)?],
    )?;
    let rowid = tx.last_insert_rowid();
    {
        let mut blob = tx.blob_open("main", "world_patch_staging", "data", rowid, false)?;
        if blob.len() as u64 != total_bytes {
            return Err(Error::Storage);
        }
        blob.write_all(bytes)?;
    }
    Ok(Response::PatchChunk { complete: false, received_bytes: bytes.len() as u64 })
}

/// Full Schema 8 table integrity checks (orphans, `world_canvas_blobs`, `world_patch_staging`,
/// `world_object_layers`, `world_layers_state`, `world_patches_idx`).
pub(super) fn verify(db: &Connection) -> Result<()> {
    for table in TABLE_NAMES {
        let orphans: u64 =
            db.query_row(&format!("SELECT count(*) FROM {table} t LEFT JOIN worlds w ON w.id=t.canvas WHERE w.id IS NULL"), [], |r| read_u64(r, 0))?;
        if orphans != 0 {
            return Err(Error::Storage);
        }
    }

    // Verify `world_canvas_blobs` matches `world_blobs` and valid PNG bounds.
    let mut bstmt = db.prepare(
        "SELECT CAST(substr(CAST(canvas AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT),\
                byte_len,width,height,color_type \
         FROM world_canvas_blobs",
    )?;
    let mut brows = bstmt.query([])?;
    while let Some(row) = brows.next()? {
        let canvas = CanvasId::new(&row.get::<_, String>(0)?).map_err(|_| Error::Storage)?;
        let hash = AssetHash::new(&row.get::<_, String>(1)?).map_err(|_| Error::Storage)?;
        let byte_len = read_u64(row, 2)?;
        let width: u32 = row.get(3)?;
        let height: u32 = row.get(4)?;
        let color_type: i64 = row.get(5)?;
        let role = role_from_code(color_type)?;
        let max_len = match role {
            PatchAssetRole::Rgba8 => MAX_PATCH_RGBA_BYTES,
            PatchAssetRole::Gray8 => MAX_PATCH_MASK_BYTES,
        };
        if byte_len == 0 || byte_len > max_len || width == 0 || height == 0 || width > MAX_PATCH_SIDE || height > MAX_PATCH_SIDE {
            return Err(Error::Storage);
        }
        let blob_total: Option<u64> = db
            .query_row("SELECT total FROM world_blobs WHERE canvas=?1 AND hash=?2", params![canvas.as_str(), hash.as_str()], |r| read_u64(r, 0))
            .optional()?;
        if blob_total != Some(byte_len) {
            return Err(Error::Storage);
        }
    }

    // Verify `world_patch_staging` bounds and device/profile bindings.
    let mut sstmt = db.prepare(
        "SELECT CAST(substr(CAST(canvas AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(profile AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(device AS BLOB),1,33) AS TEXT),\
                CAST(substr(CAST(hash AS BLOB),1,65) AS TEXT),\
                total_bytes,received_bytes,length(CAST(data AS BLOB)) \
         FROM world_patch_staging",
    )?;
    let mut srows = sstmt.query([])?;
    let mut total_staged = 0_u64;
    while let Some(row) = srows.next()? {
        let _canvas = CanvasId::new(&row.get::<_, String>(0)?).map_err(|_| Error::Storage)?;
        let profile = OwnerId::new(&row.get::<_, String>(1)?).map_err(|_| Error::Storage)?;
        let device = DeviceId::new(&row.get::<_, String>(2)?).map_err(|_| Error::Storage)?;
        let _hash = AssetHash::new(&row.get::<_, String>(3)?).map_err(|_| Error::Storage)?;
        let total_bytes = read_u64(row, 4)?;
        let received_bytes = read_u64(row, 5)?;
        let data_len = read_u64(row, 6)?;
        if total_bytes == 0 || total_bytes > MAX_PATCH_RGBA_BYTES || received_bytes > total_bytes || data_len != total_bytes {
            return Err(Error::Storage);
        }
        let bound: bool =
            db.query_row("SELECT EXISTS(SELECT 1 FROM identity_devices WHERE device=?1 AND profile=?2)", params![device.as_str(), profile.as_str()], |r| {
                r.get(0)
            })?;
        if !bound {
            return Err(Error::Storage);
        }
        total_staged = total_staged.saturating_add(total_bytes);
        if total_staged > MAX_STAGING_TOTAL_BYTES {
            return Err(Error::Storage);
        }
    }

    Ok(())
}
