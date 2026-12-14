//! Bounded local patch blob cache and chunked upload/download state for `WorldWorker`.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use photocraft_scene::{
    CanvasId,
    shared::{Edit, MAX_PATCH_RGBA_BYTES, WorldState, media::AssetHash},
    world_protocol as wire,
};
use sha2::{Digest, Sha256};

const MAX_PATCH_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PATCH_CACHE_ITEMS: usize = 4096;
pub(super) const MAX_PATCH_DOWNLOAD_QUEUE: usize = 256;
const MAX_WAITERS_PER_BLOB: usize = 16;

#[derive(Default)]
pub(super) struct PatchBlobCache {
    pub(super) auth_ticket: Option<u64>,
    entries: HashMap<(CanvasId, AssetHash), Arc<Vec<u8>>>,
    order: VecDeque<(CanvasId, AssetHash)>,
    total_bytes: usize,
}

impl PatchBlobCache {
    pub(super) fn reset(&mut self, auth_ticket: Option<u64>) {
        self.auth_ticket = auth_ticket;
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    pub(super) fn set_ticket(&mut self, auth_ticket: Option<u64>) {
        self.auth_ticket = auth_ticket;
    }

    pub(super) fn remove_canvas(&mut self, canvas: CanvasId) {
        self.order.retain(|(c, _)| *c != canvas);
        self.entries.retain(|(c, _), bytes| {
            if *c == canvas {
                self.total_bytes = self.total_bytes.saturating_sub(bytes.len());
                false
            } else {
                true
            }
        });
    }

    pub(super) fn get(&self, canvas: CanvasId, hash: AssetHash) -> Option<Arc<Vec<u8>>> {
        self.entries.get(&(canvas, hash)).cloned()
    }

    pub(super) fn contains(&self, canvas: CanvasId, hash: AssetHash) -> bool {
        self.entries.contains_key(&(canvas, hash))
    }

    pub(super) fn insert(&mut self, canvas: CanvasId, hash: AssetHash, bytes: Arc<Vec<u8>>) {
        if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_RGBA_BYTES {
            return;
        }
        let key = (canvas, hash);
        if self.entries.contains_key(&key) {
            return;
        }
        while (self.entries.len() >= MAX_PATCH_CACHE_ITEMS || self.total_bytes.saturating_add(bytes.len()) > MAX_PATCH_CACHE_BYTES) && !self.order.is_empty() {
            if let Some(evict) = self.order.pop_front()
                && let Some(old) = self.entries.remove(&evict)
            {
                self.total_bytes = self.total_bytes.saturating_sub(old.len());
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.entries.insert(key, bytes);
        self.order.push_back(key);
    }
}

pub(super) struct PatchUploadState {
    pub(super) canvas: CanvasId,
    pub(super) hash: AssetHash,
    pub(super) bytes: Vec<u8>,
    pub(super) next_offset: u64,
}

impl PatchUploadState {
    pub(super) fn next_chunk_action(&self) -> Option<wire::Action> {
        let total = self.bytes.len() as u64;
        if self.next_offset >= total {
            return None;
        }
        let start = usize::try_from(self.next_offset).ok()?;
        let end = start.saturating_add(wire::MAX_MEDIA_CHUNK_BYTES).min(self.bytes.len());
        let chunk = self.bytes.get(start..end)?.to_vec();
        Some(wire::Action::UploadPatchChunk { canvas: self.canvas, hash: self.hash, total_bytes: total, offset: self.next_offset, bytes: chunk })
    }
}

pub(super) struct PatchDownloadState {
    pub(super) canvas: CanvasId,
    pub(super) hash: AssetHash,
    pub(super) sequences: Vec<u64>,
    pub(super) bytes: Vec<u8>,
    pub(super) expected_total: Option<u64>,
}

impl PatchDownloadState {
    pub(super) fn add_sequence(&mut self, seq: u64) {
        if seq != 0 && !self.sequences.contains(&seq) && self.sequences.len() < MAX_WAITERS_PER_BLOB {
            self.sequences.push(seq);
        }
    }
}

#[derive(Default)]
pub(super) struct PatchTransferLane {
    pub(super) active_upload: Option<PatchUploadState>,
    pub(super) active_download: Option<PatchDownloadState>,
    pub(super) download_queue: VecDeque<(u64, CanvasId, AssetHash)>,
    pub(super) failed_downloads: HashSet<(CanvasId, AssetHash)>,
}

impl PatchTransferLane {
    pub(super) fn clear(&mut self) {
        self.active_upload = None;
        self.active_download = None;
        self.download_queue.clear();
        self.failed_downloads.clear();
    }

    pub(super) fn remove_canvas(&mut self, canvas: CanvasId) {
        if self.active_upload.as_ref().is_some_and(|u| u.canvas == canvas) {
            self.active_upload = None;
        }
        if self.active_download.as_ref().is_some_and(|d| d.canvas == canvas) {
            self.active_download = None;
        }
        self.download_queue.retain(|(_, c, _)| *c != canvas);
        self.failed_downloads.retain(|(c, _)| *c != canvas);
    }

    pub(super) fn has_active_work(&self) -> bool {
        self.active_upload.is_some() || self.active_download.is_some() || !self.download_queue.is_empty()
    }

    /// Queue a blob download if not already in flight or queued. Returns `false` only when queue is full.
    pub(super) fn enqueue_download(&mut self, sequence: u64, canvas: CanvasId, hash: AssetHash, front: bool) -> bool {
        if let Some(active) = &mut self.active_download
            && active.canvas == canvas
            && active.hash == hash
        {
            active.add_sequence(sequence);
            return true;
        }
        if let Some(existing) = self.download_queue.iter_mut().find(|(_, c, h)| *c == canvas && *h == hash) {
            if existing.0 == 0 && sequence != 0 {
                existing.0 = sequence;
            }
            return true;
        }
        if self.download_queue.len() >= MAX_PATCH_DOWNLOAD_QUEUE {
            return false;
        }
        if front {
            self.download_queue.push_front((sequence, canvas, hash));
        } else {
            self.download_queue.push_back((sequence, canvas, hash));
        }
        true
    }
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Returns `Some(layer)` if `action` targets an object on a layer that is currently locked in `world`.
pub(super) fn target_layer_if_locked(world: &WorldState, action: &Edit) -> Option<u8> {
    let layer = match action {
        Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => stroke.layer,
        Edit::PlaceMedia { media } => media.layer,
        Edit::AddPatch { patch } => patch.layer,
        Edit::SetStrokeVisible { stroke, .. } => world.strokes.get(stroke)?.stroke.layer,
        Edit::SetMediaVisible { media, .. } => world.media.get(media)?.media.layer,
        Edit::SetPatchVisible { patch, .. } => world.patches.get(patch)?.patch.layer,
        Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } | Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } => return None,
    };
    world.layers.get(usize::from(layer)).filter(|info| info.locked).map(|_| layer)
}
