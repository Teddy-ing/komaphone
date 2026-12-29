use super::{MAX_DURABLE_STROKES, MAX_PATCH_BLOB_CACHE_BYTES, Worlds, error};
use crate::{Result, Session};
use photocraft_scene::CanvasId;
use std::sync::Arc;

impl Worlds {
    pub(super) fn cache_patch_blob(&mut self, canvas: CanvasId, hash: photocraft_scene::shared::media::AssetHash, bytes: Arc<Vec<u8>>) {
        let key = (canvas, hash);
        self.pending_patch_blobs.remove(&key);
        if self.patch_blobs.contains_key(&key) {
            return;
        }
        let size = bytes.len();
        if size > MAX_PATCH_BLOB_CACHE_BYTES {
            return;
        }
        while self.patch_blobs_bytes.saturating_add(size) > MAX_PATCH_BLOB_CACHE_BYTES {
            if let Some(oldest) = self.patch_blobs_order.pop_front() {
                if let Some(evicted) = self.patch_blobs.remove(&oldest) {
                    self.patch_blobs_bytes = self.patch_blobs_bytes.saturating_sub(evicted.len());
                }
            } else {
                self.patch_blobs.clear();
                self.patch_blobs_bytes = 0;
                break;
            }
        }
        self.patch_blobs_bytes = self.patch_blobs_bytes.saturating_add(size);
        self.patch_blobs.insert(key, bytes);
        self.patch_blobs_order.push_back(key);
    }
    pub(super) fn record_durable_stroke(&mut self, canvas: CanvasId, stroke_id: photocraft_scene::StrokeId) {
        let key = (canvas, stroke_id);
        self.durable_strokes_order.retain(|entry| self.durable_strokes.contains(entry));
        if self.durable_strokes.contains(&key) {
            return;
        }
        while self.durable_strokes.len() >= MAX_DURABLE_STROKES {
            if let Some(oldest) = self.durable_strokes_order.pop_front() {
                self.durable_strokes.remove(&oldest);
            } else {
                self.durable_strokes.clear();
                break;
            }
        }
        if self.durable_strokes.insert(key) {
            self.durable_strokes_order.push_back(key);
        }
    }
}
pub fn new_stroke_id() -> Result<photocraft_scene::StrokeId> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(error)?;
        photocraft_scene::StrokeId::new(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).map_err(error)
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(error("Shared drawing requires the native app"))
    }
}
/// Allocate a fresh raster patch identity for Blender or Paint Bucket commits.
pub fn new_patch_id() -> Result<photocraft_scene::shared::PatchId> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(error)?;
        photocraft_scene::shared::PatchId::new(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).map_err(error)
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(error("Shared drawing requires the native app"))
    }
}
/// Allocate a fresh client operation identity so optimistic edits and outbox ops share matching IDs.
pub fn new_op_id() -> Result<photocraft_scene::shared::OpId> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(error)?;
        photocraft_scene::shared::OpId::new(&bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()).map_err(error)
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(error("Shared drawing requires the native app"))
    }
}
impl Session {
    /// Non-blocking cache lookup for a content-addressed patch PNG blob.
    pub fn world_cached_patch_blob(&self, canvas: CanvasId, hash: photocraft_scene::shared::media::AssetHash) -> Option<Arc<Vec<u8>>> {
        if let Some(bytes) = self.worlds.patch_blobs.get(&(canvas, hash)) {
            return Some(Arc::clone(bytes));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.worlds.is_local() {
                return self.worlds.local_worker.as_ref().and_then(|worker| worker.cached_patch_blob(canvas, hash));
            }
            self.worlds.worker.as_ref().and_then(|worker| worker.cached_patch_blob(canvas, hash))
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }
    /// Lookup a patch PNG blob from local memory/worker cache, or enqueue an async fetch if missing.
    pub fn world_request_patch_blob(&mut self, canvas: CanvasId, hash: photocraft_scene::shared::media::AssetHash) -> Result<Option<Arc<Vec<u8>>>> {
        if let Some(bytes) = self.world_cached_patch_blob(canvas, hash) {
            self.worlds.cache_patch_blob(canvas, hash, Arc::clone(&bytes));
            return Ok(Some(bytes));
        }
        let key = (canvas, hash);
        if self.worlds.pending_patch_blobs.contains(&key) {
            return Ok(None);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.worlds.is_local() {
                return self.local_request_patch_blob(canvas, hash);
            }
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.read_patch_blob(canvas, hash).map_err(error)?;
            self.worlds.pending_patch_blobs.insert(key);
            self.worlds.patch_blob_requests.insert(sequence, key);
            Ok(None)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Err(error("Shared canvases require the native app"))
        }
    }
}
