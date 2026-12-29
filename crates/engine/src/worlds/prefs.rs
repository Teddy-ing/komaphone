use super::{Worlds, error, now_utc_ms};
use crate::{Result, Session};
use photocraft_scene::{Bookmark, CanvasId, world_protocol as wire};

#[derive(Clone, Debug, Default)]
pub(super) struct PendingRemotePrefs {
    pub(super) reviewed_revision: u64,
    pub(super) bookmarks: Vec<Bookmark>,
    pub(super) bookmarks_updated_ms: u64,
}
#[derive(Clone, Debug, Default)]
pub(super) struct CanvasPrefsSync {
    pub(super) bookmarks_updated_ms: u64,
    pub(super) prefs_dirty: bool,
    pub(super) loaded: bool,
    pub(super) pending_remote: Option<PendingRemotePrefs>,
}
impl Worlds {
    pub(crate) fn prefs_snapshot_for_rollback(&self, canvas: CanvasId) -> Option<(u64, bool)> {
        self.prefs_sync.get(&canvas).map(|s| (s.bookmarks_updated_ms, s.prefs_dirty))
    }
    pub(crate) fn restore_prefs_snapshot(&mut self, canvas: CanvasId, prior: Option<(u64, bool)>) {
        match prior {
            Some((bookmarks_updated_ms, prefs_dirty)) => {
                let sync = self.prefs_sync.entry(canvas).or_default();
                sync.bookmarks_updated_ms = bookmarks_updated_ms;
                sync.prefs_dirty = prefs_dirty;
            }
            None => {
                self.prefs_sync.remove(&canvas);
            }
        }
    }
    pub fn sort_canvases(&mut self) {
        self.items.sort_by(|a, b| {
            let a_ms = a.updated_ms.max(self.local_mru_ms.get(&a.canvas).copied().unwrap_or(0));
            let b_ms = b.updated_ms.max(self.local_mru_ms.get(&b.canvas).copied().unwrap_or(0));
            b_ms.cmp(&a_ms).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.canvas.cmp(&b.canvas))
        });
    }
    pub(crate) fn record_local_mru(&mut self, canvas: CanvasId) {
        let now = now_utc_ms().max(1);
        let next = self.local_mru_ms.get(&canvas).copied().unwrap_or(0).max(now);
        if !self.local_mru_ms.contains_key(&canvas)
            && self.local_mru_ms.len() >= 65_536
            && let Some(oldest) = self.local_mru_ms.iter().min_by_key(|(k, v)| (*v, *k)).map(|(k, _)| *k)
        {
            self.local_mru_ms.remove(&oldest);
        }
        self.local_mru_ms.insert(canvas, next);
        self.sort_canvases();
    }
}

impl Session {
    pub fn world_save_view(&mut self) -> Result<()> {
        let active = self.worlds.active.as_ref().ok_or_else(|| error("Open a shared canvas first"))?;
        if !self.worlds.view_needs_save() {
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let sync = self.worlds.prefs_sync.get(&active.info.canvas).cloned().unwrap_or_default();
            let state = photocraft_room_client::world_queue::ViewerState {
                camera: active.viewer.camera.clone(),
                bookmarks: active.viewer.bookmarks.clone(),
                review: active.viewer.review.clone(),
                bookmarks_updated_ms: sync.bookmarks_updated_ms,
                prefs_dirty: sync.prefs_dirty,
                hidden_layers: active.viewer.hidden_layers,
                active_layer: active.viewer.active_layer.min((photocraft_scene::shared::LAYER_COUNT - 1) as u8),
            };
            let canvas = active.info.canvas;
            let viewer = active.viewer.clone();
            if self.worlds.is_local() {
                return self.local_save_view(canvas, state, viewer);
            }
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.send(photocraft_room_client::world_worker::Command::SaveView { canvas, state }).map_err(error)?;
            self.worlds.view_pending.insert(sequence, (canvas, viewer));
            self.worlds.pending.insert(sequence);
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = active;
            Err(error("Shared canvases require the native app"))
        }
    }
    pub(crate) fn mark_world_prefs_changed(&mut self, canvas: CanvasId, bookmarks_changed: bool) {
        let sync = self.worlds.prefs_sync.entry(canvas).or_default();
        sync.prefs_dirty = true;
        if bookmarks_changed {
            let now = now_utc_ms().max(1);
            sync.bookmarks_updated_ms = sync.bookmarks_updated_ms.saturating_add(1).max(now);
        }
    }
    pub(crate) fn push_world_prefs(&mut self, canvas: CanvasId, include_bookmarks: bool) {
        if self.worlds.is_local() {
            return;
        }
        let Some(active) = self.worlds.active.as_ref().filter(|a| a.info.canvas == canvas) else { return };
        let reviewed_revision = active.viewer.review.as_ref().map_or(0, |r| r.reviewed_revision);
        let sync = self.worlds.prefs_sync.get(&canvas).cloned().unwrap_or_default();
        let (bookmarks, bookmarks_updated_ms) = if include_bookmarks { (Some(active.viewer.bookmarks.clone()), sync.bookmarks_updated_ms) } else { (None, 0) };
        let _ = self.world_request(wire::Action::PutPrefs { canvas, reviewed_revision, bookmarks, bookmarks_updated_ms });
    }
    pub(crate) fn apply_pending_remote_prefs(&mut self, canvas: CanvasId) {
        if self.worlds.is_local() {
            return;
        }
        let Some(remote) = self.worlds.prefs_sync.get(&canvas).and_then(|s| s.pending_remote.clone()) else {
            return;
        };
        let Some(active) = self.worlds.active.as_mut().filter(|a| a.info.canvas == canvas) else {
            return;
        };
        let mut changed = false;
        let mut local_reviewed = 0_u64;
        let mut interval_active = false;
        if let Some(review) = active.viewer.review.as_mut() {
            interval_active = review.interval.is_some();
            let target = review.reviewed_revision.max(remote.reviewed_revision).min(active.canonical.revision);
            if target > review.reviewed_revision && !interval_active {
                review.reviewed_revision = target;
                changed = true;
            }
            local_reviewed = review.reviewed_revision;
        }
        let canonical_rev = active.canonical.revision;
        let sync = self.worlds.prefs_sync.entry(canvas).or_default();
        if remote.bookmarks_updated_ms > sync.bookmarks_updated_ms {
            active.viewer.bookmarks = remote.bookmarks.clone();
            sync.bookmarks_updated_ms = remote.bookmarks_updated_ms;
            changed = true;
        }
        let local_bm_ms = sync.bookmarks_updated_ms;
        let local_ahead = local_reviewed > remote.reviewed_revision || local_bm_ms > remote.bookmarks_updated_ms;
        sync.prefs_dirty = local_ahead;
        if !interval_active && canonical_rev >= remote.reviewed_revision {
            sync.pending_remote = None;
        }
        if changed {
            let _ = self.world_save_view();
        }
        if local_ahead {
            self.push_world_prefs(canvas, local_bm_ms > remote.bookmarks_updated_ms);
        }
    }
}
