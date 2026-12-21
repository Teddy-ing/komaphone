//! Bounded local patch blob cache and chunked upload/download state for `WorldWorker`.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use photocraft_scene::{
    CanvasId,
    shared::{Edit, MAX_PATCH_RGBA_BYTES, WorldState, media::AssetHash},
    world_protocol as wire,
};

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

pub(super) use photocraft_scene::sha256_hex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LayerLockViolation {
    Locked(u8),
    AlphaLocked(u8),
}

/// Returns `Some(LayerLockViolation)` if `action` violates full layer lock (`locked`) or
/// transparent-pixel lock (`lock_alpha`) after applying `pending` operations on top of `world`,
/// without cloning `WorldState`.
pub(super) fn target_layer_lock_violation_with_pending(
    world: &WorldState,
    pending: &[photocraft_scene::shared::WorldOp],
    action: &Edit,
) -> Option<LayerLockViolation> {
    let mut locked: [bool; photocraft_scene::LAYER_COUNT] = std::array::from_fn(|i| world.layers.get(i).is_some_and(|info| info.locked));
    let mut lock_alpha: [bool; photocraft_scene::LAYER_COUNT] = std::array::from_fn(|i| world.layers.get(i).is_some_and(|info| info.lock_alpha));
    let mut target_layer = match action {
        Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => Some(stroke.layer),
        Edit::PlaceMedia { media } => Some(media.layer),
        Edit::AddPatch { patch } => Some(patch.layer),
        Edit::SetStrokeVisible { stroke, .. } => world.strokes.get(stroke).map(|s| s.stroke.layer),
        Edit::SetMediaVisible { media, .. } => world.media.get(media).map(|m| m.media.layer),
        Edit::SetPatchVisible { patch, .. } => world.patches.get(patch).map(|p| p.patch.layer),
        Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } | Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } => return None,
    };
    for op in pending {
        match &op.action {
            Edit::UpdateLayer { layer, locked: is_locked, lock_alpha: is_lock_alpha, .. } => {
                if let Some(slot) = locked.get_mut(usize::from(*layer)) {
                    *slot = *is_locked;
                }
                if let Some(slot) = lock_alpha.get_mut(usize::from(*layer)) {
                    *slot = *is_lock_alpha;
                }
            }
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                if let Edit::SetStrokeVisible { stroke: target, .. } = action
                    && *target == stroke.id
                {
                    target_layer = Some(stroke.layer);
                }
            }
            Edit::PlaceMedia { media } => {
                if let Edit::SetMediaVisible { media: target, .. } = action
                    && *target == media.id
                {
                    target_layer = Some(media.layer);
                }
            }
            Edit::AddPatch { patch } => {
                if let Edit::SetPatchVisible { patch: target, .. } = action
                    && *target == patch.id
                {
                    target_layer = Some(patch.layer);
                }
            }
            _ => {}
        }
    }
    let layer = target_layer?;
    if locked.get(usize::from(layer)).copied().unwrap_or(false) {
        return Some(LayerLockViolation::Locked(layer));
    }
    if lock_alpha.get(usize::from(layer)).copied().unwrap_or(false) {
        let violates_alpha = match action {
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => !stroke.preserve_alpha || stroke.erase,
            Edit::PlaceMedia { media } => !media.preserve_alpha,
            Edit::AddPatch { patch } => !patch.preserve_alpha,
            Edit::SetStrokeVisible { .. }
            | Edit::SetMediaVisible { .. }
            | Edit::SetPatchVisible { .. }
            | Edit::Rename { .. }
            | Edit::PutTour { .. }
            | Edit::RemoveTour { .. }
            | Edit::UpdateLayer { .. }
            | Edit::ReorderLayers { .. } => false,
        };
        if violates_alpha {
            return Some(LayerLockViolation::AlphaLocked(layer));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_scene::{
        OwnerId, RegionKey, Srgba, Stroke, StrokeId,
        shared::{
            DeviceId, LayerBlendMode, MediaId, OpId, PatchId, PatchKind, RasterPatch, WorldOp,
            media::{AssetHash, Credit, MediaFrame, MediaPlacement, MediaSource, Provenance},
        },
    };

    #[test]
    fn target_layer_lock_violation_tracks_locked_and_lock_alpha_across_pending_ops() {
        let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
        let author = OwnerId::new(&"2".repeat(32)).unwrap();
        let device = DeviceId::new(&"3".repeat(32)).unwrap();
        let world = WorldState::new(canvas, author, "LockTest".into()).unwrap();
        let sid = StrokeId::new(&"4".repeat(32)).unwrap();
        let stroke = Stroke {
            id: sid,
            canvas,
            owner: author,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[0.0, 0.0]],
            width: 4.0,
            color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            layer: 2,
            preserve_alpha: false,
        };
        let mk = |seq: u64, action: Edit| WorldOp {
            id: OpId::new(&format!("{seq:032x}")).unwrap(),
            canvas,
            author,
            device,
            sequence: seq,
            authority_epoch: 1,
            action,
        };
        let add_op = mk(1, Edit::AddStroke { stroke: stroke.clone() });
        let lock_op = mk(
            2,
            Edit::UpdateLayer {
                layer: 2,
                name: "L3".into(),
                opacity: 1.0,
                locked: true,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: 0,
            },
        );
        let unlock_with_alpha_lock = mk(
            3,
            Edit::UpdateLayer {
                layer: 2,
                name: "L3".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: true,
                expected_revision: 1,
            },
        );
        let unlock_all = mk(
            4,
            Edit::UpdateLayer {
                layer: 2,
                name: "L3".into(),
                opacity: 1.0,
                locked: false,
                blend_mode: LayerBlendMode::Normal,
                lock_alpha: false,
                expected_revision: 2,
            },
        );
        let hide_action = Edit::SetStrokeVisible { stroke: sid, visible: false };

        assert_eq!(target_layer_lock_violation_with_pending(&world, std::slice::from_ref(&add_op), &hide_action), None);
        assert_eq!(target_layer_lock_violation_with_pending(&world, &[add_op.clone(), lock_op.clone()], &hide_action), Some(LayerLockViolation::Locked(2)));
        // Alpha lock does NOT block undo/redo (`SetStrokeVisible`).
        assert_eq!(target_layer_lock_violation_with_pending(&world, &[add_op.clone(), lock_op.clone(), unlock_with_alpha_lock.clone()], &hide_action), None);

        // Alpha lock rejects non-preserve_alpha strokes, erase strokes, patches, and media,
        // while allowing preserve_alpha == true writes.
        let pending_alpha = [add_op.clone(), lock_op.clone(), unlock_with_alpha_lock.clone()];
        assert_eq!(
            target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::AddStroke { stroke: stroke.clone() }),
            Some(LayerLockViolation::AlphaLocked(2))
        );
        let mut erase_stroke = stroke.clone();
        erase_stroke.erase = true;
        assert_eq!(
            target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::AddStroke { stroke: erase_stroke }),
            Some(LayerLockViolation::AlphaLocked(2))
        );
        let mut preserve_stroke = stroke;
        preserve_stroke.preserve_alpha = true;
        assert_eq!(target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::AddStroke { stroke: preserve_stroke.clone() }), None);

        let hash = AssetHash::new(&"a".repeat(64)).unwrap();
        let mut patch = RasterPatch {
            id: PatchId::new(&"5".repeat(32)).unwrap(),
            canvas,
            owner: author,
            layer: 2,
            anchor: RegionKey::default(),
            offset: [0.0, 0.0],
            width: 8.0,
            height: 8.0,
            pixel_w: 8,
            pixel_h: 8,
            kind: PatchKind::Fill { color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] }, mask_asset: hash, mask_byte_len: 16 },
            preserve_alpha: false,
        };
        assert_eq!(
            target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::AddPatch { patch: Box::new(patch.clone()) }),
            Some(LayerLockViolation::AlphaLocked(2))
        );
        patch.preserve_alpha = true;
        assert_eq!(target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::AddPatch { patch: Box::new(patch) }), None);

        let mut media = MediaPlacement {
            id: MediaId::new(&"6".repeat(32)).unwrap(),
            canvas,
            owner: author,
            layer: 2,
            anchor: RegionKey::default(),
            offset: [0.0, 0.0],
            width: 10.0,
            height: 10.0,
            frames: vec![MediaFrame { hash, byte_len: 16, width: 1, height: 1, duration_ms: 100 }],
            looping: false,
            provenance: Provenance {
                source: MediaSource::Canvas { canvas: CanvasId::new(&"7".repeat(32)).unwrap(), media: MediaId::new(&"8".repeat(32)).unwrap() },
                source_revision: 1,
                artifact_hash: hash,
                authors: vec![Credit { profile: author, label: "Artist".into() }],
            },
            preserve_alpha: false,
        };
        assert_eq!(
            target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::PlaceMedia { media: Box::new(media.clone()) }),
            Some(LayerLockViolation::AlphaLocked(2))
        );
        media.preserve_alpha = true;
        assert_eq!(target_layer_lock_violation_with_pending(&world, &pending_alpha, &Edit::PlaceMedia { media: Box::new(media) }), None);

        // Once unlocked again, preserve_alpha == true remains allowed.
        assert_eq!(
            target_layer_lock_violation_with_pending(
                &world,
                &[add_op, lock_op, unlock_with_alpha_lock, unlock_all],
                &Edit::AddStroke { stroke: preserve_stroke }
            ),
            None
        );
    }
}
