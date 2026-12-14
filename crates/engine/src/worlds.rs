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

const MAX_DURABLE_STROKES: usize = 1024;
const MAX_PRESENCE_REQUESTS: usize = 64;
const MAX_RETAINED_PREVIEWS_PER_CANVAS: usize = 64;
const MAX_PATCH_BLOB_CACHE_BYTES: usize = 64 * 1024 * 1024;
const RETAINED_PREVIEW_TTL: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(not(target_arch = "wasm32"))]
mod activation;
#[cfg(not(target_arch = "wasm32"))]
mod relocation;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod request_tests;
#[cfg(not(target_arch = "wasm32"))]
mod response;
mod validation;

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
#[derive(Clone, Debug)]
pub struct RetainedPreview {
    pub canvas: CanvasId,
    pub profile: OwnerId,
    pub device: DeviceId,
    pub stroke: photocraft_scene::shared::SharedStroke,
    pub last_seen: web_time::Instant,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePreview {
    pub canvas: CanvasId,
    pub invite: photocraft_scene::shared::OpId,
    pub name: String,
    pub owner_label: String,
    pub member_count: u32,
    pub expires_at_ms: u64,
    pub code_or_token: String,
    pub endpoint: Option<String>,
}

impl std::fmt::Debug for InvitePreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvitePreview")
            .field("canvas", &self.canvas)
            .field("invite", &self.invite)
            .field("name", &self.name)
            .field("owner_label", &self.owner_label)
            .field("member_count", &self.member_count)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("code_or_token", &"<redacted>")
            .field("endpoint", &self.endpoint)
            .finish()
    }
}
#[derive(Clone, Debug, Default)]
struct PendingRemotePrefs {
    reviewed_revision: u64,
    bookmarks: Vec<Bookmark>,
    bookmarks_updated_ms: u64,
}
#[derive(Clone, Debug, Default)]
struct CanvasPrefsSync {
    bookmarks_updated_ms: u64,
    prefs_dirty: bool,
    loaded: bool,
    pending_remote: Option<PendingRemotePrefs>,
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
    peers_received: Option<web_time::Instant>,
    fresh_catalog: bool,
    worker_stopped: bool,
    local_mru_ms: BTreeMap<CanvasId, u64>,
    prefs_sync: BTreeMap<CanvasId, CanvasPrefsSync>,
    optimistic_edits: VecDeque<(u64, CanvasId, photocraft_scene::shared::Edit)>,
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
    pub fn busy(&self) -> bool {
        !self.pending.is_empty()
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
    pub fn clear_invite_preview(&mut self) {
        self.invite_preview = None;
    }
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
            && self.local_mru_ms.len() >= 16_384
            && let Some(oldest) = self.local_mru_ms.iter().min_by_key(|(k, v)| (*v, *k)).map(|(k, _)| *k)
        {
            self.local_mru_ms.remove(&oldest);
        }
        self.local_mru_ms.insert(canvas, next);
        self.sort_canvases();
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
            Some(canvas) => format!("Saved locally · Synced revision {}", canvas.info.revision),
            None if self.connected() => "Private service connected".into(),
            None => "Connect to your private service to open shared canvases; local canvases remain available".into(),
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
        self.activation = self.activation.saturating_add(1);
    }
    fn cache_patch_blob(&mut self, canvas: CanvasId, hash: photocraft_scene::shared::media::AssetHash, bytes: Arc<Vec<u8>>) {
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
    fn record_durable_stroke(&mut self, canvas: CanvasId, stroke_id: photocraft_scene::StrokeId) {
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
    pub fn prune_retained_peer_previews(&mut self) {
        let now = web_time::Instant::now();
        self.retained_peer_previews.retain(|(canvas, _, stroke_id), entry| {
            if now.saturating_duration_since(entry.last_seen) >= RETAINED_PREVIEW_TTL {
                return false;
            }
            if let Some(active) = self.active.as_ref()
                && active.info.canvas == *canvas
                && (active.display.strokes.contains_key(stroke_id) || active.canonical.strokes.contains_key(stroke_id))
            {
                return false;
            }
            true
        });
    }
    pub fn retain_peer_previews(&mut self, canvas: CanvasId, peers: &[wire::Peer]) {
        self.prune_retained_peer_previews();
        let now = web_time::Instant::now();
        let local_device = self.account.as_ref().map(|a| a.device);
        let active_for_canvas = self.active.as_ref().filter(|a| a.info.canvas == canvas);
        for peer in peers {
            if peer.camera.canvas != canvas || local_device == Some(peer.device) {
                continue;
            }
            let Some(style) = &peer.stroke else {
                continue;
            };
            if peer.preview.is_empty() {
                continue;
            }
            if active_for_canvas.is_some_and(|a| a.display.strokes.contains_key(&style.id) || a.canonical.strokes.contains_key(&style.id)) {
                self.retained_peer_previews.remove(&(canvas, peer.device, style.id));
                continue;
            }
            let shared = photocraft_scene::shared::SharedStroke {
                stroke: photocraft_scene::Stroke {
                    id: style.id,
                    canvas,
                    owner: peer.profile,
                    revision: 0,
                    anchor: style.anchor,
                    points: peer.preview.clone(),
                    width: style.width,
                    color: style.color,
                    erase: style.erase,
                    brush: style.brush.clone(),
                    samples: style.samples.clone(),
                    layer: style.layer,
                },
                device: peer.device,
                provenance: None,
                visible: true,
                created_revision: 0,
                changed_revision: 0,
            };
            self.retained_peer_previews.insert(
                (canvas, peer.device, style.id),
                RetainedPreview { canvas, profile: peer.profile, device: peer.device, stroke: shared, last_seen: now },
            );
        }
        loop {
            let count = self.retained_peer_previews.keys().filter(|(c, _, _)| *c == canvas).count();
            if count <= MAX_RETAINED_PREVIEWS_PER_CANVAS {
                break;
            }
            let oldest = self.retained_peer_previews.iter().filter(|((c, _, _), _)| *c == canvas).min_by_key(|(k, v)| (v.last_seen, *k)).map(|(k, _)| *k);
            let Some(key) = oldest else { break };
            self.retained_peer_previews.remove(&key);
        }
    }
}
fn error(value: impl std::fmt::Display) -> EngineError {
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
fn apply_optimistic_edit(
    display: &mut Arc<WorldState>,
    profile: OwnerId,
    device: DeviceId,
    epoch: u64,
    sequence: u64,
    action: &photocraft_scene::shared::Edit,
) {
    if !matches!(
        action,
        photocraft_scene::shared::Edit::SetStrokeVisible { .. }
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
    let synthetic_num = (1_u128 << 127) | u128::from(sequence);
    let Ok(op_id) = photocraft_scene::shared::OpId::new(&format!("{synthetic_num:032x}")) else { return };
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
    let _ = Arc::make_mut(display).apply(&accepted);
}
/// Allocate a transient stroke identity before sending its ephemeral preview.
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
        self.worlds.worker =
            Some(photocraft_room_client::world_worker::WorldWorker::start(path.clone(), options.trusted_certificate_pem.clone()).map_err(error)?);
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
            self.worlds.saved_view = None;
            self.worlds.tour_playback = None;
            self.worlds.flight = None;
            self.worlds.invitation = None;
            self.worlds.invite_preview = None;
            self.worlds.optimistic_edits.retain(|(_, c, _)| *c != canvas);
            self.worlds.assets.reset();
            for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
            }
            self.worlds.peers.clear();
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
            let sequence = worker.send(photocraft_room_client::world_worker::Command::Edit { canvas, action: action.clone() }).map_err(error)?;
            self.worlds.pending.insert(sequence);
            if matches!(
                action,
                photocraft_scene::shared::Edit::SetStrokeVisible { .. }
                    | photocraft_scene::shared::Edit::SetMediaVisible { .. }
                    | photocraft_scene::shared::Edit::SetPatchVisible { .. }
                    | photocraft_scene::shared::Edit::UpdateLayer { .. }
                    | photocraft_scene::shared::Edit::ReorderLayers { .. }
            ) {
                self.worlds.optimistic_edits.push_back((sequence, canvas, action.clone()));
                if let (Some(account), Some(active)) = (self.worlds.account.as_ref(), self.worlds.active.as_mut())
                    && active.info.canvas == canvas
                {
                    apply_optimistic_edit(&mut active.display, account.profile, account.device, active.info.epoch, sequence, &action);
                }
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
    /// Commit a validated raster patch + PNG blobs on `canvas`, immediately caching the blobs
    /// locally and applying the patch optimistically so frame 0 renders without waiting for sync.
    pub fn world_add_patch(
        &mut self,
        canvas: CanvasId,
        patch: photocraft_scene::shared::RasterPatch,
        blobs: Vec<(photocraft_scene::shared::media::AssetHash, Vec<u8>)>,
    ) -> Result<()> {
        if self.worlds.selected != Some(canvas) || self.worlds.active.as_ref().is_none_or(|active| active.info.canvas != canvas) {
            return Err(error("Open the matching shared canvas before drawing"));
        }
        if self.worlds.active.as_ref().is_some_and(|active| active.viewer.review.as_ref().is_some_and(|review| review.interval.is_some())) {
            return Err(error("Exit catch-up playback before editing the current canvas"));
        }
        patch.validate().map_err(error)?;
        if patch.canvas != canvas {
            return Err(error("Patch belongs to another canvas"));
        }
        for (hash, bytes) in &blobs {
            self.worlds.cache_patch_blob(canvas, *hash, Arc::new(bytes.clone()));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.add_patch(canvas, patch.clone(), blobs).map_err(error)?;
            self.worlds.pending.insert(sequence);
            let action = photocraft_scene::shared::Edit::AddPatch { patch: Box::new(patch) };
            self.worlds.optimistic_edits.push_back((sequence, canvas, action.clone()));
            if let (Some(account), Some(active)) = (self.worlds.account.as_ref(), self.worlds.active.as_mut())
                && active.info.canvas == canvas
            {
                apply_optimistic_edit(&mut active.display, account.profile, account.device, active.info.epoch, sequence, &action);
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
    pub fn world_update_layer(&mut self, canvas: CanvasId, layer: u8, name: String, opacity: f32, locked: bool, expected_revision: u64) -> Result<()> {
        self.world_edit(canvas, photocraft_scene::shared::Edit::UpdateLayer { layer, name, opacity, locked, expected_revision })
    }
    pub fn world_reorder_layers(&mut self, canvas: CanvasId, order: [u8; photocraft_scene::shared::LAYER_COUNT], expected_revision: u64) -> Result<()> {
        self.world_edit(canvas, photocraft_scene::shared::Edit::ReorderLayers { order, expected_revision })
    }
    /// Non-blocking cache lookup for a content-addressed patch PNG blob.
    pub fn world_cached_patch_blob(&self, canvas: CanvasId, hash: photocraft_scene::shared::media::AssetHash) -> Option<Arc<Vec<u8>>> {
        if let Some(bytes) = self.worlds.patch_blobs.get(&(canvas, hash)) {
            return Some(Arc::clone(bytes));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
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
            let worker = self.worlds.worker.as_ref().ok_or_else(|| error("Shared canvas worker unavailable"))?;
            let sequence = worker.send(photocraft_room_client::world_worker::Command::SaveView { canvas: active.info.canvas, state }).map_err(error)?;
            self.worlds.view_pending.insert(sequence, (active.info.canvas, active.viewer.clone()));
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
        let Some(active) = self.worlds.active.as_ref().filter(|a| a.info.canvas == canvas) else { return };
        let reviewed_revision = active.viewer.review.as_ref().map_or(0, |r| r.reviewed_revision);
        let sync = self.worlds.prefs_sync.get(&canvas).cloned().unwrap_or_default();
        let (bookmarks, bookmarks_updated_ms) = if include_bookmarks { (Some(active.viewer.bookmarks.clone()), sync.bookmarks_updated_ms) } else { (None, 0) };
        let _ = self.world_request(wire::Action::PutPrefs { canvas, reviewed_revision, bookmarks, bookmarks_updated_ms });
    }
    pub(crate) fn apply_pending_remote_prefs(&mut self, canvas: CanvasId) {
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
        if self.worlds.peers_received.is_some_and(|at| at.elapsed() > std::time::Duration::from_secs(2)) {
            for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
            }
            self.worlds.peers.clear();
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
                self.worlds.optimistic_edits.retain(|(seq, _, _)| *seq != sequence);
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
                self.worlds.optimistic_edits.retain(|(_, c, _)| *c != canvas);
                self.worlds.retained_peer_previews.retain(|(c, _, _), _| *c != canvas);
                self.worlds.patch_blobs.retain(|(c, _), _| *c != canvas);
                self.worlds.patch_blobs_order.retain(|(c, _)| *c != canvas);
                self.worlds.patch_blobs_bytes = self.worlds.patch_blobs.values().map(|b| b.len()).sum();
                self.worlds.pending_patch_blobs.retain(|(c, _)| *c != canvas);
                self.worlds.patch_blob_requests.retain(|_, (c, _)| *c != canvas);
                self.thumbnail_remove(canvas);
                if self.worlds.selected == Some(canvas) {
                    self.worlds.active = None;
                    self.worlds.selected = None;
                    for (evicted_seq, _) in self.worlds.presence_requests.drain(..) {
                        self.worlds.evicted_presence_seq = self.worlds.evicted_presence_seq.max(evicted_seq);
                    }
                    self.worlds.peers.clear();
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
        self.worlds.optimistic_edits.retain(|(seq, _, _)| *seq != sequence);
        if let Some(key) = self.worlds.patch_blob_requests.remove(&sequence) {
            self.worlds.pending_patch_blobs.remove(&key);
        }
        self.worlds.requests.remove(&sequence);
        if let Some(pos) = self.worlds.presence_requests.iter().rposition(|(seq, _)| *seq == sequence) {
            self.worlds.presence_requests.remove(pos);
        }
        self.worlds.auto_open.remove(&sequence);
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
            for (seq, opt_canvas, action) in &self.worlds.optimistic_edits {
                if *opt_canvas == canvas_id {
                    apply_optimistic_edit(&mut display, account.profile, account.device, epoch, *seq, action);
                }
            }
        }
        self.worlds.active = Some(Canvas { info, canonical, display, pending, viewer, notice });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_preview_debug_redacts_code_or_token() {
        let preview = InvitePreview {
            canvas: CanvasId::new("11111111111111111111111111111111").unwrap(),
            invite: photocraft_scene::shared::OpId::new("22222222222222222222222222222222").unwrap(),
            name: "Studio".into(),
            owner_label: "Alice".into(),
            member_count: 3,
            expires_at_ms: 123_456,
            code_or_token: "SECRET-TOKEN-VALUE".into(),
            endpoint: Some("https://komaphone.example".into()),
        };
        let rendered = format!("{preview:?}");
        assert!(!rendered.contains("SECRET-TOKEN-VALUE"));
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("Studio"));
    }
}
