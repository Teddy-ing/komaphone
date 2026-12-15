//! Durable local patch PNG asset storage for offline queueing and local caching (`WorldOutbox SCHEMA = 5`).
use std::collections::BTreeMap;

use photocraft_scene::{
    CanvasId,
    shared::{Edit, MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, OpId, PatchAssetRole, RasterPatch, WorldOp, media::AssetHash},
    world_protocol as wire,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::{Activation, MAX_PENDING, MAX_QUEUE_BYTES, WorldOutbox, active, checksum, hash, integer, invalid, read_u64, sql};
use crate::{Error, Result};

const MAX_LOCAL_PATCH_BLOBS: u64 = 32_768;
const MAX_LOCAL_PATCH_BYTES: u64 = 256 * 1024 * 1024;

impl WorldOutbox {
    /// Atomically persist all referenced local patch PNG blobs (`uploaded = 0` when new) and enqueue
    /// `Edit::AddPatch` in ONE `Immediate` SQLite transaction so offline Blend/Fill edits survive restart.
    pub fn enqueue_patch(&mut self, lease: &Activation, canvas: CanvasId, patch: RasterPatch, blobs: Vec<(AssetHash, Vec<u8>)>) -> Result<WorldOp> {
        let id = OpId::new(&crate::store::random_hex(16)?).map_err(|e| invalid(&e.to_string()))?;
        self.enqueue_patch_with_id(lease, canvas, id, patch, blobs)
    }

    /// Same as [`Self::enqueue_patch`], using a caller-minted [`OpId`] so optimistic client display
    /// state and durable outbox operations share identical operation identities.
    pub fn enqueue_patch_with_id(
        &mut self,
        lease: &Activation,
        canvas: CanvasId,
        id: OpId,
        patch: RasterPatch,
        blobs: Vec<(AssetHash, Vec<u8>)>,
    ) -> Result<WorldOp> {
        patch.validate().map_err(|e| invalid(&e.to_string()))?;
        if patch.canvas != canvas || patch.owner != lease.scope.profile {
            return Err(invalid("Raster patch belongs to another canvas or account"));
        }
        let required = patch.typed_assets();
        let mut provided: BTreeMap<AssetHash, Vec<u8>> = BTreeMap::new();
        for (asset_hash, bytes) in blobs {
            if !required.iter().any(|(req_hash, _, _)| *req_hash == asset_hash) {
                return Err(invalid("Unexpected patch asset blob not referenced by raster patch"));
            }
            if let Some(existing) = provided.get(&asset_hash) {
                if *existing != bytes {
                    return Err(invalid("Duplicate patch asset blob disagrees in content"));
                }
            } else {
                provided.insert(asset_hash, bytes);
            }
        }
        for (asset_hash, expected_len, role) in &required {
            let max_bytes = match role {
                PatchAssetRole::Rgba8 => MAX_PATCH_RGBA_BYTES,
                PatchAssetRole::Gray8 => MAX_PATCH_MASK_BYTES,
            };
            if *expected_len == 0 || *expected_len > max_bytes {
                return Err(invalid("Raster patch asset byte length exceeds limit"));
            }
            if let Some(bytes) = provided.get(asset_hash)
                && (bytes.len() as u64 != *expected_len || hash(bytes) != asset_hash.as_str())
            {
                return Err(invalid("Raster patch asset bytes do not match declared hash or length"));
            }
        }

        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        active(&tx, lease)?;
        let grant: Option<(u64, u64, i64)> = tx
            .query_row("SELECT epoch,next_sequence,blocked FROM grants WHERE scope=?1 AND canvas=?2", params![lease.key, canvas.as_str()], |r| {
                Ok((read_u64(r, 0)?, read_u64(r, 1)?, r.get(2)?))
            })
            .optional()
            .map_err(sql)?;
        let (epoch, sequence, blocked) = grant.ok_or_else(|| invalid("Canvas has no authenticated grant"))?;
        if blocked != 0 {
            return Err(invalid("Canvas queue needs access or conflict recovery before adding shared edits"));
        }
        let next = sequence.checked_add(1).ok_or_else(|| invalid("Canvas sequence limit"))?;
        let next_sql = integer(next)?;
        let operation = WorldOp {
            id,
            canvas,
            author: lease.scope.profile,
            device: lease.scope.device,
            sequence,
            authority_epoch: epoch,
            action: Edit::AddPatch { patch: Box::new(patch) },
        };
        operation.validate().map_err(|e| invalid(&e.to_string()))?;
        let request = wire::Request { version: wire::VERSION, action: wire::Action::Append { operation: operation.clone() } };
        let wire_bytes = serde_json::to_vec(&request).map_err(|_| invalid("Canvas operation encoding"))?;
        if wire_bytes.len() > wire::MAX_REQUEST_BYTES {
            return Err(invalid("Canvas operation exceeds the service message limit"));
        }
        let op_bytes = serde_json::to_vec(&operation).map_err(|_| invalid("Canvas operation encoding"))?;
        let (op_count, op_total): (u64, u64) =
            tx.query_row("SELECT count(*),coalesce(sum(length(body)),0) FROM operations", [], |r| Ok((read_u64(r, 0)?, read_u64(r, 1)?))).map_err(sql)?;
        if op_count >= MAX_PENDING || op_total.saturating_add(op_bytes.len() as u64) > MAX_QUEUE_BYTES {
            return Err(Error::Busy);
        }

        let (mut blob_count, mut blob_bytes): (u64, u64) =
            tx.query_row("SELECT count(*),coalesce(sum(byte_len),0) FROM patch_blobs", [], |r| Ok((read_u64(r, 0)?, read_u64(r, 1)?))).map_err(sql)?;

        for (asset_hash, expected_len, _) in &required {
            let existing: Option<(u64, Vec<u8>, String)> = tx
                .query_row(
                    "SELECT byte_len,substr(CAST(data AS BLOB),1,?4),row_hash FROM patch_blobs WHERE scope=?1 AND canvas=?2 AND hash=?3",
                    params![lease.key, canvas.as_str(), asset_hash.as_str(), (MAX_PATCH_RGBA_BYTES + 1) as i64],
                    |r| Ok((read_u64(r, 0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(sql)?;
            if let Some((stored_len, stored_data, stored_row_hash)) = existing {
                if stored_len != *expected_len
                    || stored_data.len() as u64 != stored_len
                    || checksum(&lease.key, canvas, &stored_data) != stored_row_hash
                    || hash(&stored_data) != asset_hash.as_str()
                {
                    return Err(invalid("Saved local patch asset failed integrity check; preserve recovery data"));
                }
                if let Some(supplied) = provided.get(asset_hash)
                    && *supplied != stored_data
                {
                    return Err(invalid("Supplied patch asset disagrees with saved content"));
                }
            } else {
                let Some(bytes) = provided.get(asset_hash) else {
                    return Err(invalid("Missing local PNG bytes for raster patch"));
                };
                if blob_count >= MAX_LOCAL_PATCH_BLOBS || blob_bytes.saturating_add(bytes.len() as u64) > MAX_LOCAL_PATCH_BYTES {
                    return Err(Error::Busy);
                }
                tx.execute(
                    "INSERT INTO patch_blobs(scope,canvas,hash,byte_len,uploaded,data,row_hash) VALUES(?1,?2,?3,?4,0,?5,?6)",
                    params![
                        lease.key,
                        canvas.as_str(),
                        asset_hash.as_str(),
                        integer(bytes.len() as u64)?,
                        bytes.as_slice(),
                        checksum(&lease.key, canvas, bytes),
                    ],
                )
                .map_err(sql)?;
                blob_count = blob_count.saturating_add(1);
                blob_bytes = blob_bytes.saturating_add(bytes.len() as u64);
            }
        }

        tx.execute(
            "INSERT INTO operations VALUES(?1,?2,?3,?4,?5,?6,?7,NULL)",
            params![lease.key, id.as_str(), canvas.as_str(), integer(epoch)?, integer(sequence)?, op_bytes, checksum(&lease.key, canvas, &op_bytes)],
        )
        .map_err(sql)?;
        tx.execute("UPDATE grants SET next_sequence=?3 WHERE scope=?1 AND canvas=?2", params![lease.key, canvas.as_str(), next_sql]).map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(operation)
    }

    /// Persist a verified patch PNG blob locally (`uploaded = true` when downloaded from the service).
    pub fn save_patch_blob(&mut self, lease: &Activation, canvas: CanvasId, hash_id: AssetHash, bytes: &[u8], uploaded: bool) -> Result<()> {
        if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_RGBA_BYTES || hash(bytes) != hash_id.as_str() {
            return Err(invalid("Invalid local patch asset bytes or checksum"));
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        active(&tx, lease)?;
        let existing: Option<(u64, i64, String)> = tx
            .query_row(
                "SELECT byte_len,uploaded,row_hash FROM patch_blobs WHERE scope=?1 AND canvas=?2 AND hash=?3",
                params![lease.key, canvas.as_str(), hash_id.as_str()],
                |r| Ok((read_u64(r, 0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let row_hash = checksum(&lease.key, canvas, bytes);
        if let Some((stored_len, stored_uploaded, stored_hash)) = existing {
            if stored_len != bytes.len() as u64 || stored_hash != row_hash {
                return Err(invalid("Saved local patch asset conflicts with existing checksum"));
            }
            if uploaded && stored_uploaded == 0 {
                tx.execute("UPDATE patch_blobs SET uploaded=1 WHERE scope=?1 AND canvas=?2 AND hash=?3", params![lease.key, canvas.as_str(), hash_id.as_str()])
                    .map_err(sql)?;
            }
        } else {
            let (blob_count, blob_bytes): (u64, u64) =
                tx.query_row("SELECT count(*),coalesce(sum(byte_len),0) FROM patch_blobs", [], |r| Ok((read_u64(r, 0)?, read_u64(r, 1)?))).map_err(sql)?;
            if blob_count >= MAX_LOCAL_PATCH_BLOBS || blob_bytes.saturating_add(bytes.len() as u64) > MAX_LOCAL_PATCH_BYTES {
                return Err(Error::Busy);
            }
            tx.execute(
                "INSERT INTO patch_blobs(scope,canvas,hash,byte_len,uploaded,data,row_hash) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![lease.key, canvas.as_str(), hash_id.as_str(), integer(bytes.len() as u64)?, i64::from(u8::from(uploaded)), bytes, row_hash,],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// Read and integrity-check a locally cached or pending patch PNG blob.
    pub fn load_patch_blob(&self, lease: &Activation, canvas: CanvasId, hash_id: AssetHash) -> Result<Option<Vec<u8>>> {
        active(&self.db, lease)?;
        let row: Option<(u64, Vec<u8>, String)> = self
            .db
            .query_row(
                "SELECT byte_len,substr(CAST(data AS BLOB),1,?4),row_hash FROM patch_blobs WHERE scope=?1 AND canvas=?2 AND hash=?3",
                params![lease.key, canvas.as_str(), hash_id.as_str(), (MAX_PATCH_RGBA_BYTES + 1) as i64],
                |r| Ok((read_u64(r, 0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((byte_len, data, row_hash)) = row else {
            return Ok(None);
        };
        if byte_len == 0
            || byte_len > MAX_PATCH_RGBA_BYTES
            || data.len() as u64 != byte_len
            || checksum(&lease.key, canvas, &data) != row_hash
            || hash(&data) != hash_id.as_str()
        {
            return Err(invalid("Saved local patch asset checksum failed; preserve recovery data"));
        }
        Ok(Some(data))
    }

    pub fn has_patch_blob(&self, lease: &Activation, canvas: CanvasId, hash_id: AssetHash) -> Result<bool> {
        active(&self.db, lease)?;
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM patch_blobs WHERE scope=?1 AND canvas=?2 AND hash=?3)",
                params![lease.key, canvas.as_str(), hash_id.as_str()],
                |r| r.get(0),
            )
            .map_err(sql)
    }

    pub fn mark_patch_blob_uploaded(&mut self, lease: &Activation, canvas: CanvasId, hash_id: AssetHash) -> Result<()> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        active(&tx, lease)?;
        tx.execute("UPDATE patch_blobs SET uploaded=1 WHERE scope=?1 AND canvas=?2 AND hash=?3", params![lease.key, canvas.as_str(), hash_id.as_str()])
            .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// Return the next un-uploaded local blob referenced by a pending `Edit::AddPatch` operation, if any.
    pub fn next_pending_patch_blob(&self, lease: &Activation, canvas: CanvasId, op: &WorldOp) -> Result<Option<(AssetHash, Vec<u8>)>> {
        active(&self.db, lease)?;
        let Edit::AddPatch { patch } = &op.action else {
            return Ok(None);
        };
        for (asset_hash, expected_len) in patch.asset_hashes() {
            let row: Option<(i64, u64, Vec<u8>, String)> = self
                .db
                .query_row(
                    "SELECT uploaded,byte_len,substr(CAST(data AS BLOB),1,?4),row_hash FROM patch_blobs WHERE scope=?1 AND canvas=?2 AND hash=?3",
                    params![lease.key, canvas.as_str(), asset_hash.as_str(), (MAX_PATCH_RGBA_BYTES + 1) as i64],
                    |r| Ok((r.get(0)?, read_u64(r, 1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(sql)?;
            let Some((uploaded, byte_len, data, row_hash)) = row else {
                return Err(invalid("Pending raster patch asset is missing from local storage; preserve recovery data"));
            };
            if byte_len != expected_len
                || byte_len > MAX_PATCH_RGBA_BYTES
                || data.len() as u64 != byte_len
                || checksum(&lease.key, canvas, &data) != row_hash
                || hash(&data) != asset_hash.as_str()
            {
                return Err(invalid("Pending raster patch asset checksum failed; preserve recovery data"));
            }
            if uploaded == 0 {
                return Ok(Some((asset_hash, data)));
            }
        }
        Ok(None)
    }
}
