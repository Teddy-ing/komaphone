//! Native shared-canvas engine seam. Credentials stay inside the client worker;
//! presentation receives only the current account's authorized scene and queue state.
use crate::{EngineError, Result, Session};
use photocraft_scene::{
    Bookmark, Camera, CanvasId, OwnerId,
    shared::{DeviceId, ReviewState, WorldState},
    world_protocol as wire,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

pub(super) const MAX_DURABLE_STROKES: usize = 1024;
const MAX_PRESENCE_REQUESTS: usize = 64;
pub(super) const MAX_RETAINED_PREVIEWS_PER_CANVAS: usize = 64;
pub(super) const MAX_PATCH_BLOB_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub(super) const RETAINED_PREVIEW_TTL: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(not(target_arch = "wasm32"))]
mod activation;
#[cfg(not(target_arch = "wasm32"))]
mod relocation;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod request_tests;
#[cfg(not(target_arch = "wasm32"))]
mod response;
mod validation;

mod patch_cache;
mod prefs;
mod previews;

pub use patch_cache::{new_op_id, new_patch_id, new_stroke_id};
use prefs::{CanvasPrefsSync, PendingRemotePrefs};
pub use previews::{InvitePreview, RetainedPreview};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Account {
    pub endpoint: String,
    pub profile: OwnerId,
    pub device: DeviceId,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Viewer {
    pub camera: Camera,
    pub bookmarks: Vec<Bookmark>,
    pub review: Option<ReviewState>,
    #[serde(default)]
    pub hidden_layers: u8,
    #[serde(default)]
    pub active_layer: u8,
}
pub struct Canvas {
    pub info: wire::CanvasSummary,
    pub canonical: Arc<WorldState>,
    pub display: Arc<WorldState>,
    pub pending: usize,
    pub viewer: Viewer,
    pub notice: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recovery {
    pub operation: photocraft_scene::shared::WorldOp,
    pub reason: String,
}
#[derive(Clone)]
struct PreparedWorldIndex {
    canvas: CanvasId,
    revision: u64,
    layers_revision: u64,
    strokes_len: usize,
    patches_len: usize,
    media_len: usize,
    layers: [photocraft_scene::shared::WorldLayer; photocraft_scene::shared::LAYER_COUNT],
    index: Arc<crate::world_tiles::WorldSceneIndex>,
}

#[derive(Default)]
pub struct Worlds {
    pub account: Option<Account>,
    pub items: Vec<wire::CanvasSummary>,
    pub trash: Vec<wire::TrashedCanvas>,
    pub people: Vec<wire::Person>,
    pub members: Vec<wire::Member>,
    pub peers: Vec<wire::Peer>,
    pub retained_peer_previews: BTreeMap<(CanvasId, DeviceId, photocraft_scene::StrokeId), RetainedPreview>,
    pub dropped_previews: u64,
    pub active: Option<Canvas>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub activation: u64,
    pub tour_playback: Option<photocraft_scene::shared::tours::TourPlayback>,
    pub flight: Option<crate::canvases::Flight>,
    pub invitation: Option<serde_json::Value>,
    pub invite_preview: Option<InvitePreview>,
    pub assets: crate::world_assets::Assets,
    pub thumbnails: crate::world_thumbnails::Thumbnails,
    pub copy_source: Option<(CanvasId, photocraft_scene::shared::SharedMedia)>,
    pub stroke_copy_source: Option<(Arc<WorldState>, photocraft_scene::StrokeId, photocraft_scene::shared::media::Credit)>,
    pub durable_strokes: BTreeSet<(CanvasId, photocraft_scene::StrokeId)>,
    durable_strokes_order: VecDeque<(CanvasId, photocraft_scene::StrokeId)>,
    pub recovery: Vec<Recovery>,
    pub recovery_next: Option<photocraft_scene::shared::OpId>,
    recovery_sequence: Option<u64>,
    pub(crate) configured: bool,
    pending: BTreeSet<u64>,
    saved_view: Option<(CanvasId, Viewer)>,
    view_pending: BTreeMap<u64, (CanvasId, Viewer)>,
    requests: BTreeMap<u64, wire::Action>,
    presence_requests: VecDeque<(u64, CanvasId)>,
    evicted_presence_seq: u64,
    pub(crate) selected: Option<CanvasId>,
    auto_open: BTreeSet<u64>,
    pub peers_received: Option<web_time::Instant>,
    fresh_catalog: bool,
    worker_stopped: bool,
    local_mru_ms: BTreeMap<CanvasId, u64>,
    prefs_sync: BTreeMap<CanvasId, CanvasPrefsSync>,
    optimistic_edits: VecDeque<(u64, CanvasId, photocraft_scene::shared::OpId, photocraft_scene::shared::Edit)>,
    prepared_index: Option<PreparedWorldIndex>,
    patch_blobs: BTreeMap<(CanvasId, photocraft_scene::shared::media::AssetHash), Arc<Vec<u8>>>,
    patch_blobs_order: VecDeque<(CanvasId, photocraft_scene::shared::media::AssetHash)>,
    patch_blobs_bytes: usize,
    pending_patch_blobs: BTreeSet<(CanvasId, photocraft_scene::shared::media::AssetHash)>,
    patch_blob_requests: BTreeMap<u64, (CanvasId, photocraft_scene::shared::media::AssetHash)>,
    #[cfg(not(target_arch = "wasm32"))]
    worker: Option<photocraft_room_client::world_worker::WorldWorker>,
    #[cfg(not(target_arch = "wasm32"))]
    worker_config: Option<(std::path::PathBuf, Option<Vec<u8>>)>,
    #[cfg(not(target_arch = "wasm32"))]
    access_request: Option<activation::Request>,
    #[cfg(not(target_arch = "wasm32"))]
    relocation_pending: Option<(u64, photocraft_party::RequestId)>,
    #[cfg(not(target_arch = "wasm32"))]
    wakeup: photocraft_room_client::WakeupNotifier,
    history_backfill: Option<(CanvasId, u64)>,
}
impl Worlds {
    pub fn available(&self) -> bool {
        self.configured
    }
    pub fn connected(&self) -> bool {
        self.account.is_some()
    }
    pub fn worker_stopped(&self) -> bool {
        self.worker_stopped
    }
    pub fn world_history_loading(&self, canvas: CanvasId) -> bool {
        self.history_backfill.is_some_and(|(c, _)| c == canvas)
    }
    pub fn busy(&self) -> bool {
        !self.pending.is_empty()
    }
    /// Exact remaining duration until the earliest armed peer TTL (`peers_received` 6 s TTL
    /// or any `retained_peer_previews` 5 s TTL) expires, or `None` when none are armed.
    pub fn next_peer_ttl_remaining(&self) -> Option<std::time::Duration> {
        let now = web_time::Instant::now();
        let mut earliest: Option<std::time::Duration> = None;
        if let Some(received_at) = self.peers_received {
            let ttl = std::time::Duration::from_secs(6);
            let rem = ttl.saturating_sub(now.saturating_duration_since(received_at)).max(std::time::Duration::from_millis(1));
            earliest = Some(earliest.map_or(rem, |prev| prev.min(rem)));
        }
        for entry in self.retained_peer_previews.values() {
            let rem = RETAINED_PREVIEW_TTL.saturating_sub(now.saturating_duration_since(entry.last_seen)).max(std::time::Duration::from_millis(1));
            earliest = Some(earliest.map_or(rem, |prev| prev.min(rem)));
        }
        earliest
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_wakeup(&self, wakeup: photocraft_room_client::WakeupCallback) {
        self.wakeup.set(Some(wakeup.clone()));
        if let Some(worker) = &self.worker {
            worker.set_wakeup(wakeup.clone());
        }
        self.assets.set_wakeup(wakeup.clone());
        self.thumbnails.set_wakeup(wakeup);
    }
    /// True when local mutation/upload requests other than viewport/review state checkpoints are in flight.
    pub fn has_pending_edits(&self) -> bool {
        self.pending.iter().any(|seq| !self.view_pending.contains_key(seq))
    }
    pub fn pending_local_sequences(&self) -> Vec<u64> {
        self.pending.iter().copied().collect()
    }
    /// Whether the latest camera/review state still needs a save request. In-flight
    /// identical snapshots are coalesced; `busy` remains true until acknowledgment.
    pub fn view_needs_save(&self) -> bool {
        let Some(active) = &self.active else { return false };
        let latest = self.view_pending.values().rev().find(|(canvas, _)| *canvas == active.info.canvas).or(self.saved_view.as_ref());
        latest.is_none_or(|(canvas, viewer)| *canvas != active.info.canvas || *viewer != active.viewer)
    }
    pub fn requests_pending(&self) -> usize {
        self.requests
            .values()
            .filter(|action| !matches!(action, wire::Action::Presence { .. } | wire::Action::Peers { .. }))
            .count()
            .saturating_add(usize::from(self.recovery_sequence.is_some()))
    }
    pub fn presence_requests_pending(&self) -> usize {
        self.presence_requests
            .len()
            .saturating_add(self.requests.values().filter(|action| matches!(action, wire::Action::Presence { .. } | wire::Action::Peers { .. })).count())
    }
    pub fn status(&self) -> String {
        if self.has_pending_edits() {
            return "Saving locally…".into();
        }
        match &self.active {
            Some(canvas) if canvas.pending > 0 => {
                let edits = if canvas.pending == 1 { "1 edit".to_owned() } else { format!("{} edits", canvas.pending) };
                format!("Saved locally · {edits} waiting to sync")
            }
            Some(canvas) => {
                let server_rev = self.items.iter().find(|item| item.canvas == canvas.info.canvas).map_or(canvas.info.revision, |item| item.revision);
                if server_rev > canvas.info.revision {
                    format!("Syncing updates ({} → {server_rev})…", canvas.info.revision)
                } else {
                    format!("Saved locally · Synced revision {}", canvas.info.revision)
                }
            }
            None if self.connected() => "Private service connected".into(),
            None => "Connect to your private service to open shared canvases; local canvases remain available".into(),
        }
    }
    pub fn set_prepared_index(&mut self, index: Arc<crate::world_tiles::WorldSceneIndex>) {
        let world = index.world();
        self.prepared_index = Some(PreparedWorldIndex {
            canvas: world.canvas,
            revision: world.revision,
            layers_revision: world.layers_revision,
            strokes_len: world.strokes.len(),
            patches_len: world.patches.len(),
            media_len: world.media.len(),
            layers: world.layers.clone(),
            index,
        });
    }

    pub fn clear_prepared_index(&mut self) {
        self.prepared_index = None;
    }

    pub fn prepared_index_for(&self, world: &WorldState) -> Option<Arc<crate::world_tiles::WorldSceneIndex>> {
        let cached = self.prepared_index.as_ref()?;
        if cached.canvas == world.canvas
            && cached.revision == world.revision
            && cached.layers_revision == world.layers_revision
            && cached.strokes_len == world.strokes.len()
            && cached.patches_len == world.patches.len()
            && cached.media_len == world.media.len()
            && cached.layers == world.layers
        {
            Some(Arc::clone(&cached.index))
        } else {
            None
        }
    }

    fn clear_private(&mut self) {
        self.error = None;
        self.notice = None;
        self.items.clear();
        self.trash.clear();
        self.people.clear();
        self.members.clear();
        self.peers.clear();
        self.retained_peer_previews.clear();
        self.dropped_previews = 0;
        self.peers_received = None;
        self.fresh_catalog = false;
        self.local_mru_ms.clear();
        self.prefs_sync.clear();
        self.optimistic_edits.clear();
        self.prepared_index = None;
        self.patch_blobs.clear();
        self.patch_blobs_order.clear();
        self.patch_blobs_bytes = 0;
        self.pending_patch_blobs.clear();
        self.patch_blob_requests.clear();
        self.active = None;
        self.tour_playback = None;
        self.flight = None;
        self.invitation = None;
        self.invite_preview = None;
        self.assets.reset();
        self.thumbnails.reset();
        self.copy_source = None;
        self.stroke_copy_source = None;
        self.durable_strokes.clear();
        self.durable_strokes_order.clear();
        self.recovery.clear();
        self.recovery_next = None;
        self.recovery_sequence = None;
        self.pending.clear();
        self.saved_view = None;
        self.view_pending.clear();
        self.requests.clear();
        self.presence_requests.clear();
        self.evicted_presence_seq = 0;
        self.selected = None;
        self.auto_open.clear();
        self.history_backfill = None;
        self.activation = self.activation.saturating_add(1);
    }
}
pub(super) fn error(value: impl std::fmt::Display) -> EngineError {
    EngineError::Other(value.to_string())
}
pub(crate) fn now_utc_ms() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}
#[cfg(not(target_arch = "wasm32"))]
fn apply_optimistic_edit(
    display: &mut Arc<WorldState>,
    profile: OwnerId,
    device: DeviceId,
    epoch: u64,
    op_id: photocraft_scene::shared::OpId,
    action: &photocraft_scene::shared::Edit,
) {
    if !matches!(
        action,
        photocraft_scene::shared::Edit::AddStroke { .. }
            | photocraft_scene::shared::Edit::SetStrokeVisible { .. }
            | photocraft_scene::shared::Edit::SetMediaVisible { .. }
            | photocraft_scene::shared::Edit::AddPatch { .. }
            | photocraft_scene::shared::Edit::SetPatchVisible { .. }
            | photocraft_scene::shared::Edit::UpdateLayer { .. }
            | photocraft_scene::shared::Edit::ReorderLayers { .. }
    ) || epoch == 0
    {
        return;
    }
    let Ok(seq) = display.next_sequence(device) else { return };
    let Some(rev) = display.revision.checked_add(1) else { return };
    let accepted = photocraft_scene::shared::AcceptedOp {
        revision: rev,
        op: photocraft_scene::shared::WorldOp {
            id: op_id,
            canvas: display.canvas,
            author: profile,
            device,
            sequence: seq,
            authority_epoch: epoch,
            action: action.clone(),
        },
    };
    if let Err(err) = Arc::make_mut(display).apply(&accepted) {
        let cid = display.canvas.as_str();
        let prefix = cid.get(..12).unwrap_or(cid);
        eprintln!("komaphone optimistic edit skipped (canvas={prefix}…, rev={rev}): {err}");
    }
}
/// Allocate a transient stroke identity before sending its ephemeral preview.
impl Session {
    pub fn world_recovery_page(&mut self, after: Option<photocraft_scene::shared::OpId>) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.send(photocraft_room_client::world_worker::Command::RecoveryPage { after, limit: 128 }).map_err(error)?;
            self.worlds.recovery_sequence = Some(sequence);
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = after;
            Err(error("Shared recovery requires the native app"))
        }
    }
    pub fn world_resume_recovery(&mut self, canvas: CanvasId) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.send(photocraft_room_client::world_worker::Command::ResumeRecovery { canvas }).map_err(error)?;
            self.worlds.requests.insert(sequence, wire::Action::Info { canvas });
            self.worlds.pending.insert(sequence);
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = canvas;
            Err(error("Shared recovery requires the native app"))
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn enable_worlds(&mut self, path: std::path::PathBuf, options: photocraft_room_client::ClientOptions) -> Result<()> {
        if self.worlds.configured {
            return Err(error("Shared canvas storage is already configured"));
        }
        self.configure_canvas_linking(options.trusted_certificate_pem.clone());
        self.enable_world_assets(path.with_extension("media"))?;
        self.enable_world_thumbnails(path.with_extension("thumbnails"), options.trusted_certificate_pem.clone())?;
        let worker = photocraft_room_client::world_worker::WorldWorker::start(path.clone(), options.trusted_certificate_pem.clone()).map_err(error)?;
        if let Some(wakeup) = self.worlds.wakeup.get() {
            worker.set_wakeup(wakeup);
        }
        self.worlds.worker = Some(worker);
        self.worlds.worker_config = Some((path, options.trusted_certificate_pem));
        self.worlds.worker_stopped = false;
        self.worlds.evicted_presence_seq = 0;
        self.worlds.configured = true;
        Ok(())
    }
    pub fn set_presence(&mut self, action: wire::Action) -> Result<u64> {
        let canvas = match &action {
            wire::Action::Presence { canvas, .. } | wire::Action::Peers { canvas } => *canvas,
            _ => return Err(error("Presence fast path only accepts Presence or Peers actions")),
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvases require the native app"))?;
            let sequence = worker.presence(action).map_err(error)?;
            while self.worlds.presence_requests.len() >= MAX_PRESENCE_REQUESTS {
                if let Some((evicted_seq, _)) = self.worlds.presence_requests.pop_front() {
                    self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
                }
            }
            self.worlds.presence_requests.push_back((sequence, canvas));
            Ok(sequence)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = canvas;
            Err(error("Shared canvases require the native app"))
        }
    }
    pub fn world_request(&mut self, action: wire::Action) -> Result<u64> {
        if matches!(action, wire::Action::Presence { .. }) {
            return self.set_presence(action);
        }
        // Read-only duplicate queries may share a reply.
        if let Some((sequence, _)) = self.worlds.requests.iter().find(|(_, pending)| {
            matches!(
                (pending, &action),
                (wire::Action::Peers { canvas: a }, wire::Action::Peers { canvas: b })
                    | (wire::Action::GetPrefs { canvas: a }, wire::Action::GetPrefs { canvas: b })
                    | (wire::Action::Members { canvas: a, after: None, .. }, wire::Action::Members { canvas: b, after: None, .. })
                    if a == b
            )
        }) {
            return Ok(*sequence);
        }
        if self.worlds.requests.len() >= 128 {
            return Err(error("Shared canvas requests are busy; try again shortly"));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvases require the native app"))?;
            let sequence = worker.send(photocraft_room_client::world_worker::Command::Request(action.clone())).map_err(error)?;
            self.worlds.requests.insert(sequence, action.clone());
            if !matches!(
                action,
                wire::Action::Presence { .. }
                    | wire::Action::Peers { .. }
                    | wire::Action::FetchMedia { .. }
                    | wire::Action::Info { .. }
                    | wire::Action::Events { .. }
                    | wire::Action::GetPrefs { .. }
            ) {
                self.worlds.error = None;
            }
            Ok(sequence)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = action;
            Err(error("Shared canvases require the native app"))
        }
    }
    pub fn world_create(&mut self, canvas: CanvasId, name: String) -> Result<()> {
        photocraft_scene::validate_name(&name).map_err(error)?;
        let sequence = self.world_request(wire::Action::Create { canvas, name })?;
        self.worlds.auto_open.insert(sequence);
        Ok(())
    }
    pub fn world_open(&mut self, canvas: CanvasId) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.worlds.view_needs_save() {
                self.world_save_view()?;
            }
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvases require the native app"))?;
            let sequence = worker.send(photocraft_room_client::world_worker::Command::Open(canvas)).map_err(error)?;
            self.worlds.requests.insert(sequence, wire::Action::Info { canvas });
            self.worlds.selected = Some(canvas);
            self.worlds.active = None;
            self.worlds.prepared_index = None;
            self.worlds.saved_view = None;
            self.worlds.tour_playback = None;
            self.worlds.flight = None;
            self.worlds.invitation = None;
            self.worlds.invite_preview = None;
            self.worlds.optimistic_edits.retain(|(_, c, _, _)| *c != canvas);
            self.worlds.assets.reset();
            for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
            }
            self.worlds.peers.clear();
            self.worlds.peers_received = None;
            self.worlds.members.clear();
            self.worlds.error = None;
            self.worlds.activation = self.worlds.activation.saturating_add(1);
            self.worlds.record_local_mru(canvas);
            if let Some(sync) = self.worlds.prefs_sync.get_mut(&canvas) {
                sync.loaded = false;
            }
            let _ = self.world_request(wire::Action::GetPrefs { canvas });
            let _ = self.world_request(wire::Action::Members { canvas, after: None, limit: wire::MAX_PAGE });
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = canvas;
            Err(error("Shared canvases require the native app"))
        }
    }
    /// Ensure full pre-checkpoint history (`base_revision == 0`) is loaded for `canvas` so
    /// historical catch-up review replay can step back before the latest checkpoint.
    /// Returns `Ok(true)` when a new load/backfill request was dispatched.
    pub fn world_ensure_full_history(&mut self, canvas: CanvasId) -> Result<bool> {
        if self.worlds.active.as_ref().is_some_and(|active| active.info.canvas == canvas && active.canonical.has_full_history()) {
            if self.worlds.history_backfill.is_some_and(|(c, _)| c == canvas) {
                self.worlds.history_backfill = None;
            }
            return Ok(false);
        }
        if self.worlds.history_backfill.is_some_and(|(c, _)| c == canvas) {
            return Ok(false);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.load_full_history(canvas).map_err(error)?;
            self.worlds.history_backfill = Some((canvas, sequence));
            Ok(true)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = canvas;
            Err(error("Shared canvases require the native app"))
        }
    }
    pub fn world_edit(&mut self, canvas: CanvasId, action: photocraft_scene::shared::Edit) -> Result<()> {
        if self.worlds.selected != Some(canvas) || self.worlds.active.as_ref().is_none_or(|active| active.info.canvas != canvas) {
            return Err(error("Open the matching shared canvas before drawing"));
        }
        if self.worlds.active.as_ref().is_some_and(|active| active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some())) {
            return Err(error("Exit catch-up playback before editing the current canvas"));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let optimistic = matches!(
                action,
                photocraft_scene::shared::Edit::AddStroke { .. }
                    | photocraft_scene::shared::Edit::SetStrokeVisible { .. }
                    | photocraft_scene::shared::Edit::SetMediaVisible { .. }
                    | photocraft_scene::shared::Edit::SetPatchVisible { .. }
                    | photocraft_scene::shared::Edit::UpdateLayer { .. }
                    | photocraft_scene::shared::Edit::ReorderLayers { .. }
            );
            if optimistic {
                let op_id = new_op_id()?;
                let sequence = worker.edit_with_id(canvas, op_id, action.clone()).map_err(error)?;
                self.worlds.pending.insert(sequence);
                self.worlds.optimistic_edits.push_back((sequence, canvas, op_id, action.clone()));
                if let (Some(account), Some(active)) = (self.worlds.account.as_ref(), self.worlds.active.as_mut())
                    && active.info.canvas == canvas
                {
                    apply_optimistic_edit(&mut active.display, account.profile, account.device, active.info.epoch, op_id, &action);
                    self.worlds.prepared_index = None;
                }
            } else {
                let sequence = worker.send(photocraft_room_client::world_worker::Command::Edit { canvas, action: action.clone() }).map_err(error)?;
                self.worlds.pending.insert(sequence);
            }
            self.worlds.record_local_mru(canvas);
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = action;
            Err(error("Shared canvases require the native app"))
        }
    }
    /// Commit a locally rendered/validated raster patch (`FinishedBlendPatch`) directly via
    /// `world_add_patch` without round-tripping through JSON base64 or PNG re-decoding on the UI thread.
    pub fn world_commit_trusted_patch(
        &mut self,
        canvas: CanvasId,
        patch: photocraft_scene::shared::RasterPatch,
        blobs: Vec<(photocraft_scene::shared::media::AssetHash, Vec<u8>)>,
    ) -> Result<()> {
        let active = self.worlds.active.as_ref().ok_or_else(|| error("Open the matching shared canvas before drawing"))?;
        if self.worlds.selected != Some(canvas) || active.info.canvas != canvas {
            return Err(error("Open the matching shared canvas before drawing"));
        }
        let profile = self.worlds.account.as_ref().ok_or_else(|| error("Connect your profile to the private service first"))?.profile;
        if patch.owner != profile {
            return Err(error("Patch owner does not match the active profile"));
        }
        let layer_idx = usize::from(patch.layer);
        let layer = active.display.layers.get(layer_idx).ok_or_else(|| error("Layer index must be between 0 and 7"))?;
        if layer.locked {
            return Err(error("Unlock this layer before drawing"));
        }
        if layer.lock_alpha && !patch.preserve_alpha {
            return Err(error("Transparent pixels are locked on this layer"));
        }
        self.worlds.tour_playback = None;
        self.world_add_patch(canvas, patch, blobs)
    }
    /// Commit a validated raster patch + PNG blobs on `canvas`, immediately caching the blobs
    /// locally and applying the patch optimistically so frame 0 renders without waiting for sync.
    pub fn world_add_patch(
        &mut self,
        canvas: CanvasId,
        patch: photocraft_scene::shared::RasterPatch,
        blobs: Vec<(photocraft_scene::shared::media::AssetHash, Vec<u8>)>,
    ) -> Result<()> {
        let active = self.worlds.active.as_ref().ok_or_else(|| error("Open the matching shared canvas before drawing"))?;
        if self.worlds.selected != Some(canvas) || active.info.canvas != canvas {
            return Err(error("Open the matching shared canvas before drawing"));
        }
        if active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some()) {
            return Err(error("Exit catch-up playback before editing the current canvas"));
        }
        patch.validate().map_err(error)?;
        if patch.canvas != canvas {
            return Err(error("Patch belongs to another canvas"));
        }
        photocraft_scene::shared::validate_layer_write_locks(&active.display.layers, patch.layer, patch.preserve_alpha, false).map_err(error)?;
        for (hash, bytes) in &blobs {
            self.worlds.cache_patch_blob(canvas, *hash, Arc::new(bytes.clone()));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let op_id = new_op_id()?;
            let sequence = worker.add_patch_with_id(canvas, op_id, patch.clone(), blobs).map_err(error)?;
            self.worlds.pending.insert(sequence);
            let action = photocraft_scene::shared::Edit::AddPatch { patch: Box::new(patch) };
            self.worlds.optimistic_edits.push_back((sequence, canvas, op_id, action.clone()));
            if let (Some(account), Some(active)) = (self.worlds.account.as_ref(), self.worlds.active.as_mut())
                && active.info.canvas == canvas
            {
                apply_optimistic_edit(&mut active.display, account.profile, account.device, active.info.epoch, op_id, &action);
                self.worlds.prepared_index = None;
            }
            self.worlds.record_local_mru(canvas);
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (patch, blobs);
            Err(error("Shared canvases require the native app"))
        }
    }
    pub fn world_set_patch_visible(&mut self, canvas: CanvasId, patch: photocraft_scene::shared::PatchId, visible: bool) -> Result<()> {
        self.world_edit(canvas, photocraft_scene::shared::Edit::SetPatchVisible { patch, visible })
    }
    pub fn world_update_layer(&mut self, canvas: CanvasId, layer: photocraft_scene::shared::WorldLayer, expected_revision: u64) -> Result<()> {
        self.world_edit(
            canvas,
            photocraft_scene::shared::Edit::UpdateLayer {
                layer: layer.id,
                name: layer.name,
                opacity: layer.opacity,
                locked: layer.locked,
                blend_mode: layer.blend_mode,
                lock_alpha: layer.lock_alpha,
                expected_revision,
            },
        )
    }
    pub fn world_reorder_layers(&mut self, canvas: CanvasId, order: [u8; photocraft_scene::shared::LAYER_COUNT], expected_revision: u64) -> Result<()> {
        self.world_edit(canvas, photocraft_scene::shared::Edit::ReorderLayers { order, expected_revision })
    }
    pub fn poll_worlds(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        loop {
            let polled = self.worlds.worker.as_ref().map(|worker| worker.poll());
            match polled {
                Some(Ok(event)) => self.world_event(event),
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    if !self.worlds.worker_stopped {
                        self.world_event(photocraft_room_client::world_worker::Event::Stopped { message: String::new() });
                    }
                    break;
                }
                _ => break,
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.poll_world_assets();
        self.poll_world_thumbnails();
        // Matches server `PEER_TTL_MS = 6_000` (Batch 7 #3 / SK-A10) paired with EW-23 idle heartbeat.
        if self.worlds.peers_received.is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(6)) {
            for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
            }
            self.worlds.peers.clear();
            self.worlds.peers_received = None;
        }
        self.worlds.prune_retained_peer_previews();
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn world_event(&mut self, event: photocraft_room_client::world_worker::Event) {
        use photocraft_room_client::world_worker::Event;
        if self.world_relocation_event(&event) {
            return;
        }
        if !self.world_event_current(&event) {
            return;
        }
        match event {
            Event::Activated { .. } | Event::Relocated { .. } => {}
            Event::Stopped { message } => {
                let formatted = if message.trim().is_empty() {
                    "Background sync stopped; reopen or reconnect your profile".to_owned()
                } else if self.worlds.access_request.as_ref().is_some_and(|r| r.awaiting) {
                    format!("Shared canvas storage worker stopped: {message}. Resolve the storage error and restart Komaphone.")
                } else {
                    format!("Background sync stopped: {message}; reopen or reconnect your profile")
                };
                self.worlds.error = Some(formatted);
                self.worlds.worker_stopped = true;
                self.worlds.pending.clear();
                self.worlds.view_pending.clear();
                self.worlds.optimistic_edits.clear();
                self.worlds.pending_patch_blobs.clear();
                self.worlds.patch_blob_requests.clear();
                self.worlds.requests.clear();
                self.worlds.presence_requests.clear();
                self.worlds.evicted_presence_seq = 0;
                self.worlds.auto_open.clear();
                self.worlds.recovery_sequence = None;
                self.worlds.relocation_pending = None;
                self.worlds.history_backfill = None;
                for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                    self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
                }
                self.worlds.peers.clear();
                self.worlds.peers_received = None;
            }
            Event::CachedCanvases { items } => {
                if !self.worlds.fresh_catalog {
                    if self.worlds.items.len().saturating_add(items.len()) > 16_384 {
                        self.worlds.error = Some("Downloaded canvas directory exceeds the local display limit".into());
                    } else {
                        self.worlds.items.extend(items);
                        self.worlds.sort_canvases();
                        self.thumbnail_catalog_changed();
                    }
                }
            }
            Event::PresenceDropped { sequence } => {
                self.worlds.requests.remove(&sequence);
                if let Some(pos) = self.worlds.presence_requests.iter().rposition(|(seq, _)| *seq == sequence) {
                    self.worlds.presence_requests.remove(pos);
                }
                self.worlds.dropped_previews = self.worlds.dropped_previews.saturating_add(1);
            }
            Event::Saved { sequence, operation } => {
                self.worlds.optimistic_edits.retain(|(seq, _, _, _)| *seq != sequence);
                if !self.worlds.pending.remove(&sequence) {
                    return;
                }
                if let photocraft_scene::shared::Edit::AddStroke { stroke } | photocraft_scene::shared::Edit::CopyStroke { stroke, .. } = operation.action {
                    self.worlds.record_durable_stroke(operation.canvas, stroke.id);
                }
                self.worlds.error = None;
            }
            Event::PatchBlob { sequence, canvas, hash, bytes } => {
                self.worlds.patch_blob_requests.remove(&sequence);
                self.worlds.pending_patch_blobs.remove(&(canvas, hash));
                self.worlds.cache_patch_blob(canvas, hash, bytes);
            }
            Event::ViewSaved { sequence, .. } => {
                self.worlds.pending.remove(&sequence);
                if let Some((canvas, viewer)) = self.worlds.view_pending.remove(&sequence)
                    && self.worlds.active.as_ref().is_some_and(|active| active.info.canvas == canvas)
                {
                    self.worlds.saved_view = Some((canvas, viewer));
                }
            }
            Event::Revoked { canvas } => {
                self.worlds.items.retain(|item| item.canvas != canvas);
                self.worlds.local_mru_ms.remove(&canvas);
                self.worlds.prefs_sync.remove(&canvas);
                self.worlds.optimistic_edits.retain(|(_, c, _, _)| *c != canvas);
                self.worlds.retained_peer_previews.retain(|(c, _, _), _| *c != canvas);
                self.worlds.patch_blobs.retain(|(c, _), _| *c != canvas);
                self.worlds.patch_blobs_order.retain(|(c, _)| *c != canvas);
                self.worlds.patch_blobs_bytes = self.worlds.patch_blobs.values().map(|b| b.len()).sum();
                self.worlds.pending_patch_blobs.retain(|(c, _)| *c != canvas);
                self.worlds.patch_blob_requests.retain(|_, (c, _)| *c != canvas);
                if self.worlds.history_backfill.is_some_and(|(c, _)| c == canvas) {
                    self.worlds.history_backfill = None;
                }
                self.thumbnail_remove(canvas);
                if self.worlds.selected == Some(canvas) {
                    self.worlds.active = None;
                    self.worlds.prepared_index = None;
                    self.worlds.selected = None;
                    for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                        self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
                    }
                    self.worlds.peers.clear();
                    self.worlds.peers_received = None;
                    self.worlds.members.clear();
                    self.worlds.tour_playback = None;
                    self.worlds.assets.reset();
                    self.worlds.activation = self.worlds.activation.saturating_add(1);
                    self.worlds.notice =
                        Some("Canvas access ended. Downloaded artwork and saved offline edits remain available for recovery on this account.".into());
                }
            }
            Event::CanvasMembersChanged { canvas } => {
                if self.worlds.selected == Some(canvas) {
                    if !self.worlds.requests.values().any(|a| matches!(a, wire::Action::Members { canvas: c, after: None, .. } if *c == canvas)) {
                        let _ = self.world_request(wire::Action::Members { canvas, after: None, limit: wire::MAX_PAGE });
                    }
                    if !self.worlds.requests.values().any(|a| matches!(a, wire::Action::Info { canvas: c } if *c == canvas)) {
                        let _ = self.world_request(wire::Action::Info { canvas });
                    }
                }
            }
            Event::RecoveryPage { sequence, page } => {
                if self.worlds.recovery_sequence == Some(sequence) {
                    self.worlds.recovery = page
                        .items
                        .into_iter()
                        .map(|item| {
                            let reason = match item.reason {
                                photocraft_room_client::world_queue::RecoveryReason::LayerLocked => "Layer is locked".to_owned(),
                                other => format!("{other:?}"),
                            };
                            Recovery { operation: item.operation, reason }
                        })
                        .collect();
                    self.worlds.recovery_next = page.next;
                    self.worlds.recovery_sequence = None;
                }
            }
            Event::RecoveryResumed { sequence, .. } => {
                self.worlds.pending.remove(&sequence);
                self.worlds.error = None;
                self.worlds.notice = Some("New edits are enabled. Conflicting originals remain in Saved edits for recovery.".into());
            }
            Event::Error { sequence, message } => self.world_event_error(sequence, message),
            Event::State { info, canonical, display, pending, view, notice } => {
                self.world_event_state(info, canonical, display, pending, view, notice);
            }
            Event::Response { sequence, response } => self.world_response(sequence, response),
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn world_event_error(&mut self, sequence: u64, message: String) {
        self.world_asset_error(sequence, &message);
        self.worlds.pending.remove(&sequence);
        self.worlds.view_pending.remove(&sequence);
        self.worlds.optimistic_edits.retain(|(seq, _, _, _)| *seq != sequence);
        if let Some(key) = self.worlds.patch_blob_requests.remove(&sequence) {
            self.worlds.pending_patch_blobs.remove(&key);
        }
        self.worlds.requests.remove(&sequence);
        if let Some(pos) = self.worlds.presence_requests.iter().rposition(|(seq, _)| *seq == sequence) {
            self.worlds.presence_requests.remove(pos);
        }
        self.worlds.auto_open.remove(&sequence);
        if self.worlds.history_backfill.is_some_and(|(_, seq)| seq == sequence) {
            self.worlds.history_backfill = None;
        }
        self.worlds.error =
            Some(if message.eq_ignore_ascii_case("layer is locked") || message.contains("LayerLocked") { "Layer is locked".to_owned() } else { message });
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn world_event_state(
        &mut self,
        info: wire::CanvasSummary,
        canonical: Arc<WorldState>,
        mut display: Arc<WorldState>,
        pending: usize,
        view: Option<photocraft_room_client::world_queue::ViewerState>,
        notice: Option<String>,
    ) {
        if let Some(item) = self.worlds.items.iter_mut().find(|item| item.canvas == info.canvas) {
            let updated_ms = info.updated_ms.max(item.updated_ms);
            *item = info.clone();
            item.updated_ms = updated_ms;
        }
        self.worlds.sort_canvases();
        self.thumbnail_observe(&info, Arc::clone(&canonical));
        if self.worlds.selected != Some(info.canvas) {
            return;
        }
        if !self.worlds.worker_stopped {
            self.worlds.error = None;
        }
        let canvas_id = info.canvas;
        if canonical.has_full_history() && self.worlds.history_backfill.is_some_and(|(c, _)| c == canvas_id) {
            self.worlds.history_backfill = None;
        }
        let existing = self.worlds.active.take();
        let save_baseline = existing.is_none() && view.is_none();
        let loaded_view = existing.is_none() && view.is_some();
        let viewer = if let Some(existing) = existing {
            existing.viewer
        } else if let Some(view) = view {
            let sync = self.worlds.prefs_sync.entry(canvas_id).or_default();
            sync.bookmarks_updated_ms = sync.bookmarks_updated_ms.max(view.bookmarks_updated_ms);
            sync.prefs_dirty = sync.prefs_dirty || view.prefs_dirty;
            Viewer {
                camera: view.camera,
                bookmarks: view.bookmarks,
                review: view.review,
                hidden_layers: view.hidden_layers,
                active_layer: view.active_layer.min((photocraft_scene::shared::LAYER_COUNT - 1) as u8),
            }
        } else {
            let review = self.worlds.account.as_ref().and_then(|a| ReviewState::first_visit(canvas_id, a.profile, canonical.revision).ok());
            Viewer { camera: photocraft_scene::coordinates::home(canvas_id), bookmarks: vec![], review, hidden_layers: 0, active_layer: 0 }
        };
        if loaded_view {
            self.worlds.saved_view = Some((canvas_id, viewer.clone()));
        }
        if let Some(account) = self.worlds.account.as_ref() {
            let epoch = info.epoch;
            for (_, opt_canvas, op_id, action) in &self.worlds.optimistic_edits {
                if *opt_canvas == canvas_id {
                    apply_optimistic_edit(&mut display, account.profile, account.device, epoch, *op_id, action);
                }
            }
        }
        self.worlds.active = Some(Canvas { info, canonical, display, pending, viewer, notice });
        self.worlds.prepared_index = None;
        self.worlds.prune_retained_peer_previews();
        if save_baseline && let Err(error) = self.world_save_view() {
            self.worlds.error = Some(error.to_string());
        }
        self.apply_pending_remote_prefs(canvas_id);
        if !self.worlds.prefs_sync.get(&canvas_id).is_some_and(|s| s.loaded) {
            let _ = self.world_request(wire::Action::GetPrefs { canvas: canvas_id });
        }
    }
}
