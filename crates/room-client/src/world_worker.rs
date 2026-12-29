//! Responsive native canvas coordinator. HTTP runs on a separate bounded worker,
//! so a network timeout cannot delay the local durable edit acknowledgment.
use crate::worker::fence::{AuthFence, Priority, Stamped};
use crate::{
    Error, Outbox, Result, Transport,
    world_queue::{Activation, RecoveryPage, RecoveryReason, ViewerState, WorldOutbox, WorldScope},
    world_replica::WorldReplica,
};
use photocraft_scene::{
    CanvasId, LAYER_COUNT, OwnerId,
    shared::{AcceptedOp, DeviceId, Edit, MAX_PATCH_RGBA_BYTES, OpId, PatchId, RasterPatch, WorldLayer, WorldOp, WorldState, media::AssetHash},
    world_protocol::{self as wire, Action, Response},
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
pub mod thumbnail;

/// Secret-bearing handoff inside the native process only. Never Debug/Serialize.
pub struct WorldAccess {
    scope: WorldScope,
    credential: String,
    auth: Option<(Arc<AuthFence>, u64, bool)>,
}
impl PartialEq for WorldAccess {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.credential == other.credential
            && match (&self.auth, &other.auth) {
                (None, None) => true,
                (Some((a, at, ap)), Some((b, bt, bp))) => Arc::ptr_eq(a, b) && at >> 1 == bt >> 1 && ap == bp,
                _ => false,
            }
    }
}
impl Eq for WorldAccess {}
/// Fresh service-confirmed profile/writer proof. Only the authenticated transport
/// can construct this value; it cannot be supplied by JSON or a claimed account.
pub struct VerifiedWorldIdentity {
    scope: WorldScope,
    verified_at: Instant,
}
impl VerifiedWorldIdentity {
    pub fn scope(&self) -> &WorldScope {
        &self.scope
    }
    pub fn fresh(&self) -> bool {
        self.verified_at.elapsed() <= Duration::from_secs(60)
    }
}
impl WorldAccess {
    pub(crate) fn for_relocation(scope: WorldScope, credential: String) -> Result<Self> {
        photocraft_party::protocol::validate_secret(&credential).map_err(other)?;
        Ok(Self { scope, credential, auth: None })
    }
    pub fn from_room(store: &Outbox) -> Result<Option<Self>> {
        let status = store.status();
        if !store.active() || !status.paired {
            return Ok(None);
        }
        let Some(profile) = status.profile else { return Ok(None) };
        let Some(endpoint) = status.endpoint else { return Ok(None) };
        let scope = WorldScope::new(&endpoint, OwnerId::new(profile.id.as_str()).map_err(other)?, DeviceId::new(profile.device.as_str()).map_err(other)?)?;
        Ok(Some(Self { scope, credential: store.credential()?, auth: None }))
    }
    pub fn scope(&self) -> &WorldScope {
        &self.scope
    }
    /// Native secret-bearing handoff only; never serialize or log the copy.
    pub fn copy_for_worker(&self) -> Self {
        Self { scope: self.scope.clone(), credential: self.credential.clone(), auth: self.auth.clone() }
    }
    pub(crate) fn with_auth_fence(mut self, fence: Arc<AuthFence>, ticket: u64, allow_paused: bool) -> Self {
        self.auth = Some((fence, ticket, allow_paused));
        self
    }
    fn check_active(&self) -> Result<()> {
        if let Some((fence, ticket, _)) = &self.auth {
            fence.check(*ticket)?;
        }
        Ok(())
    }
    pub(super) fn attach_auth(&self, transport: &Transport) -> Transport {
        match &self.auth {
            Some((fence, ticket, true)) => transport.with_auth_fence_current(Arc::clone(fence), *ticket),
            Some((fence, ticket, false)) => transport.with_auth_fence(Arc::clone(fence), *ticket),
            None => transport.clone(),
        }
    }
    fn transport(&self, certificate: Option<&[u8]>) -> Result<Transport> {
        Ok(self.attach_auth(&Transport::new(certificate)?))
    }
    pub fn verify_identity(&self, trusted_certificate: Option<&[u8]>) -> Result<VerifiedWorldIdentity> {
        let response = self.transport(trusted_certificate)?.call_world(
            &self.scope.endpoint,
            &self.credential,
            &wire::Request { version: wire::VERSION, action: Action::Identity {} },
        )?;
        let Response::Identity { profile, device } = response else {
            return Err(other("The service did not verify the account and device identity"));
        };
        if profile != self.scope.profile || device != self.scope.device {
            return Err(other("Stored account or device does not match the authenticated service identity; preserve local artwork and reconnect"));
        }
        Ok(VerifiedWorldIdentity { scope: self.scope.clone(), verified_at: Instant::now() })
    }
}

pub enum Command {
    Relocate { relocation: crate::AccountRelocation, access: WorldAccess },
    Access(Option<WorldAccess>),
    Request(Action),
    Open(CanvasId),
    LoadFullHistory(CanvasId),
    Edit { canvas: CanvasId, action: Edit },
    EditWithId { canvas: CanvasId, id: OpId, action: Edit },
    AddPatch { canvas: CanvasId, patch: Box<RasterPatch>, blobs: Vec<(AssetHash, Vec<u8>)> },
    AddPatchWithId { canvas: CanvasId, id: OpId, patch: Box<RasterPatch>, blobs: Vec<(AssetHash, Vec<u8>)> },
    ReadPatchBlob { canvas: CanvasId, hash: AssetHash },
    SaveView { canvas: CanvasId, state: ViewerState },
    RecoveryPage { after: Option<OpId>, limit: usize },
    ResumeRecovery { canvas: CanvasId },
    Retry,
}
pub enum Event {
    Relocated {
        sequence: u64,
        id: photocraft_party::RequestId,
    },
    Activated {
        sequence: u64,
        scope: Option<WorldScope>,
    },
    /// This worker has terminated; unlike request errors this is independent of account scope.
    Stopped {
        message: String,
    },
    CachedCanvases {
        items: Vec<wire::CanvasSummary>,
    },
    PresenceDropped {
        sequence: u64,
    },
    Response {
        sequence: u64,
        response: Response,
    },
    Saved {
        sequence: u64,
        operation: WorldOp,
    },
    PatchBlob {
        sequence: u64,
        canvas: CanvasId,
        hash: AssetHash,
        bytes: Arc<Vec<u8>>,
    },
    ViewSaved {
        sequence: u64,
        canvas: CanvasId,
    },
    Revoked {
        canvas: CanvasId,
    },
    CanvasMembersChanged {
        canvas: CanvasId,
    },
    RecoveryPage {
        sequence: u64,
        page: RecoveryPage,
    },
    RecoveryResumed {
        sequence: u64,
        canvas: CanvasId,
    },
    State {
        info: wire::CanvasSummary,
        canonical: Arc<WorldState>,
        display: Arc<WorldState>,
        pending: usize,
        view: Option<ViewerState>,
        notice: Option<String>,
    },
    Error {
        sequence: u64,
        message: String,
    },
}
struct Envelope {
    sequence: u64,
    ticket: u64,
    command: Command,
}
struct PresenceEnvelope {
    sequence: u64,
    ticket: u64,
    action: Action,
}
#[derive(Default)]
struct Wakeup {
    ready: Mutex<bool>,
    cond: Condvar,
}
impl Wakeup {
    fn notify(&self) {
        let mut guard = self.ready.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = true;
        self.cond.notify_one();
    }
    fn clear(&self) {
        let mut guard = self.ready.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = false;
    }
    fn wait_timeout(&self, duration: Duration) {
        let guard = self.ready.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*guard {
            let _ = self.cond.wait_timeout(guard, duration);
        }
    }
}
struct Job {
    ticket: u64,
    auth: Option<(Arc<AuthFence>, u64, bool)>,
    generation: u64,
    sequence: u64,
    endpoint: String,
    credential: String,
    action: Action,
}
impl Job {
    fn call(&self, transport: &Transport, fence: &Arc<AuthFence>) -> Result<Response> {
        let mut transport = transport.with_auth_fence(Arc::clone(fence), self.ticket);
        if let Some((parent, ticket, _)) = &self.auth {
            transport = transport.with_auth_fence(Arc::clone(parent), *ticket);
        }
        transport.call_world(&self.endpoint, &self.credential, &wire::Request { version: wire::VERSION, action: self.action.clone() })
    }
}
struct Reply {
    generation: u64,
    sequence: u64,
    action: Action,
    result: Result<Response>,
}
pub struct WorldWorker {
    alive: Arc<std::sync::atomic::AtomicBool>,
    tx: SyncSender<Envelope>,
    rx: Receiver<Stamped<Event>>,
    sequence: AtomicU64,
    _join: JoinHandle<()>,
    auth_fence: Arc<AuthFence>,
    priority: Arc<Priority<Envelope>>,
    presence_slot: Arc<Mutex<Option<PresenceEnvelope>>>,
    wakeup: Arc<Wakeup>,
    ui_wakeup: crate::WakeupNotifier,
    patch_cache: Arc<Mutex<patch::PatchBlobCache>>,
}
fn other(value: impl std::fmt::Display) -> Error {
    Error::Invalid(value.to_string())
}
fn upload_action(operation: WorldOp) -> Result<Action> {
    if matches!(operation.action, Edit::CopyStroke { .. }) {
        return Ok(Action::RemixStroke { operation });
    }
    use photocraft_scene::shared::media::MediaSource;
    let source = if let Edit::PlaceMedia { media } = &operation.action { Some(media.provenance.source.clone()) } else { None };
    match source {
        Some(MediaSource::Gallery { room: Some(room), .. }) => Ok(Action::RemixGame { operation, room }),
        Some(MediaSource::Canvas { canvas, media }) => Ok(Action::RemixCanvas { operation, source_canvas: canvas, source_media: media }),
        Some(_) => Err(other("Prepare the authorized gallery source before placing media")),
        None => Ok(Action::Append { operation }),
    }
}
impl WorldWorker {
    pub fn start(database: PathBuf, trusted_certificate: Option<Vec<u8>>) -> Result<Self> {
        let (tx, commands) = mpsc::sync_channel::<Envelope>(32);
        let (events, rx) = mpsc::sync_channel(32);
        let auth_fence = Arc::new(AuthFence::default());
        let priority = Arc::new(Priority::default());
        let presence_slot = Arc::new(Mutex::new(None));
        let wakeup = Arc::new(Wakeup::default());
        let ui_wakeup = crate::WakeupNotifier::default();
        let patch_cache = Arc::new(Mutex::new(patch::PatchBlobCache::default()));
        let worker_fence = Arc::clone(&auth_fence);
        let worker_priority = Arc::clone(&priority);
        let worker_presence = Arc::clone(&presence_slot);
        let worker_wakeup = Arc::clone(&wakeup);
        let worker_ui_wakeup = ui_wakeup.clone();
        let exit_ui_wakeup = ui_wakeup.clone();
        let worker_patch_cache = Arc::clone(&patch_cache);
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let running = Arc::clone(&alive);
        let join = std::thread::Builder::new()
            .name("komaphone-world-local".into())
            .spawn(move || {
                if let Err(error) = run(
                    database,
                    trusted_certificate,
                    commands,
                    &events,
                    Arc::clone(&worker_fence),
                    worker_priority,
                    worker_presence,
                    worker_wakeup,
                    worker_ui_wakeup,
                    worker_patch_cache,
                ) {
                    running.store(false, Ordering::Release);
                    let _ = events.try_send(Stamped { ticket: worker_fence.ticket(), value: Event::Stopped { message: error.to_string() } });
                }
                running.store(false, Ordering::Release);
                exit_ui_wakeup.wake();
            })
            .map_err(|e| Error::Storage(e.to_string()))?;
        Ok(Self { tx, rx, sequence: AtomicU64::new(1), _join: join, auth_fence, priority, presence_slot, wakeup, ui_wakeup, alive, patch_cache })
    }
    pub fn set_wakeup(&self, wakeup: crate::WakeupCallback) {
        self.ui_wakeup.set(Some(wakeup));
        if !self.alive.load(Ordering::Acquire) {
            self.ui_wakeup.wake();
        }
    }
    pub fn load_full_history(&self, canvas: CanvasId) -> Result<u64> {
        self.send(Command::LoadFullHistory(canvas))
    }
    pub fn add_patch(&self, canvas: CanvasId, patch: RasterPatch, blobs: Vec<(AssetHash, Vec<u8>)>) -> Result<u64> {
        self.send(Command::AddPatch { canvas, patch: Box::new(patch), blobs })
    }
    pub fn add_patch_with_id(&self, canvas: CanvasId, id: OpId, patch: RasterPatch, blobs: Vec<(AssetHash, Vec<u8>)>) -> Result<u64> {
        self.send(Command::AddPatchWithId { canvas, id, patch: Box::new(patch), blobs })
    }
    pub fn edit_with_id(&self, canvas: CanvasId, id: OpId, action: Edit) -> Result<u64> {
        self.send(Command::EditWithId { canvas, id, action })
    }
    pub fn set_patch_visible(&self, canvas: CanvasId, patch: PatchId, visible: bool) -> Result<u64> {
        self.send(Command::Edit { canvas, action: Edit::SetPatchVisible { patch, visible } })
    }
    pub fn update_layer(&self, canvas: CanvasId, layer: WorldLayer, expected_revision: u64) -> Result<u64> {
        self.send(Command::Edit {
            canvas,
            action: Edit::UpdateLayer {
                layer: layer.id,
                name: layer.name,
                opacity: layer.opacity,
                locked: layer.locked,
                blend_mode: layer.blend_mode,
                lock_alpha: layer.lock_alpha,
                expected_revision,
            },
        })
    }
    pub fn reorder_layers(&self, canvas: CanvasId, order: [u8; LAYER_COUNT], expected_revision: u64) -> Result<u64> {
        self.send(Command::Edit { canvas, action: Edit::ReorderLayers { order, expected_revision } })
    }
    pub fn read_patch_blob(&self, canvas: CanvasId, hash: AssetHash) -> Result<u64> {
        self.send(Command::ReadPatchBlob { canvas, hash })
    }
    pub fn cached_patch_blob(&self, canvas: CanvasId, hash: AssetHash) -> Option<Arc<Vec<u8>>> {
        let guard = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ticket = guard.auth_ticket?;
        if !self.auth_fence.allowed(ticket) {
            return None;
        }
        guard.get(canvas, hash)
    }
    pub fn pause_authenticated(&self) {
        self.auth_fence.pause();
    }
    pub fn send(&self, command: Command) -> Result<u64> {
        if !self.alive.load(Ordering::Acquire) {
            self.pause_authenticated();
            return Err(Error::Unavailable);
        }
        let sequence = self.sequence.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)).map_err(|_| Error::Busy)?;
        if matches!(command, Command::Access(_) | Command::Relocate { .. }) {
            self.pause_authenticated();
            self.priority.put(Envelope { sequence, ticket: self.auth_fence.ticket(), command });
        } else {
            self.tx.try_send(Envelope { sequence, ticket: self.auth_fence.ticket(), command }).map_err(|err| match err {
                mpsc::TrySendError::Full(_) => Error::Busy,
                mpsc::TrySendError::Disconnected(_) => Error::Unavailable,
            })?;
        }
        self.wakeup.notify();
        Ok(sequence)
    }
    pub fn presence(&self, action: Action) -> Result<u64> {
        if !self.alive.load(Ordering::Acquire) {
            self.pause_authenticated();
            return Err(Error::Unavailable);
        }
        if !matches!(action, Action::Presence { .. } | Action::Peers { .. }) {
            return Err(other("Presence lane only accepts Presence or Peers actions"));
        }
        let sequence = self.sequence.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)).map_err(|_| Error::Busy)?;
        let ticket = self.auth_fence.ticket();
        {
            let mut slot = self.presence_slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let preserve_sample = matches!(
                (&action, slot.as_ref()),
                (Action::Peers { canvas }, Some(existing))
                    if existing.ticket == ticket
                        && matches!(&existing.action, Action::Presence { canvas: c, .. } if c == canvas)
            );
            if !preserve_sample {
                *slot = Some(PresenceEnvelope { sequence, ticket, action });
            }
        }
        self.wakeup.notify();
        Ok(sequence)
    }
    pub fn poll(&self) -> std::result::Result<Event, TryRecvError> {
        loop {
            let event = self.rx.try_recv()?;
            if matches!(event.value, Event::Saved { .. } | Event::ViewSaved { .. } | Event::Stopped { .. })
                || (self.auth_fence.current(event.ticket)
                    && (!self.auth_fence.paused()
                        || matches!(event.value, Event::Activated { scope: None, .. } | Event::Relocated { .. } | Event::Error { .. })))
            {
                return Ok(event.value);
            }
        }
    }
}
impl Drop for WorldWorker {
    fn drop(&mut self) {
        self.pause_authenticated();
        self.wakeup.notify();
    }
}

const CHECKPOINT_CATCHUP_GAP: u64 = 256;
const MAX_CHECKPOINT_RETRIES: u8 = 3;
const MAX_APPEND_BATCH_BYTES: usize = 512 * 1024;
const HTTP_POLL_FALLBACK: Duration = Duration::from_millis(500);
const HTTP_POLL_WS_SAFETY_NET: Duration = Duration::from_secs(30);

const MAX_CLIENT_CKPT_BACKLOG: usize = 4;

enum CkptJob {
    CompressLocal { generation: u64, canvas: CanvasId, world: Arc<WorldState>, chain_hash: String },
    VerifyStaged { generation: u64, meta: Box<(wire::CanvasSummary, wire::CheckpointRef)>, compressed: Vec<u8> },
}

enum CkptResult {
    LocalReady {
        generation: u64,
        result: Result<crate::world_queue::PreparedLocalCheckpoint>,
    },
    StagedVerified {
        generation: u64,
        meta: Box<(wire::CanvasSummary, wire::CheckpointRef)>,
        compressed: Vec<u8>,
        result: Result<Box<(photocraft_scene::shared::WorldCheckpoint, WorldState)>>,
    },
}

#[derive(Default)]
struct ClientCkptQueueState {
    verify_jobs: VecDeque<CkptJob>,
    local_jobs: BTreeMap<CanvasId, CkptJob>,
    closed: bool,
}

impl ClientCkptQueueState {
    fn push(&mut self, job: CkptJob) {
        match job {
            CkptJob::CompressLocal { canvas, .. } => {
                if !self.local_jobs.contains_key(&canvas)
                    && self.local_jobs.len() >= MAX_CLIENT_CKPT_BACKLOG
                    && let Some(first) = self.local_jobs.keys().next().copied()
                {
                    self.local_jobs.remove(&first);
                }
                self.local_jobs.insert(canvas, job);
            }
            CkptJob::VerifyStaged { .. } => {
                if self.verify_jobs.len() >= MAX_CLIENT_CKPT_BACKLOG {
                    let _ = self.verify_jobs.pop_front();
                }
                self.verify_jobs.push_back(job);
            }
        }
    }

    fn pop(&mut self) -> Option<CkptJob> {
        if let Some(job) = self.verify_jobs.pop_front() {
            return Some(job);
        }
        let first = self.local_jobs.keys().next().copied()?;
        self.local_jobs.remove(&first)
    }
}

fn spawn_client_ckpt_worker(queue: Arc<(Mutex<ClientCkptQueueState>, Condvar)>, done_tx: SyncSender<CkptResult>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("komaphone-world-ckpt".into()).spawn(move || {
        loop {
            let job = {
                let mut guard = queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while guard.verify_jobs.is_empty() && guard.local_jobs.is_empty() && !guard.closed {
                    guard = queue.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if guard.closed {
                    return;
                }
                guard.pop()
            };
            let Some(job) = job else { continue };
            let res = match job {
                CkptJob::CompressLocal { generation, canvas, world, chain_hash } => {
                    let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let ckpt = world.to_checkpoint();
                        WorldOutbox::prepare_local_checkpoint(canvas, &ckpt, chain_hash)
                    }))
                    .unwrap_or_else(|_| Err(other("Background local checkpoint compression failed")));
                    CkptResult::LocalReady { generation, result: prepared }
                }
                CkptJob::VerifyStaged { generation, meta, compressed } => {
                    let verified = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        WorldOutbox::verify_staged_checkpoint(&meta.0, &meta.1, &compressed).map(Box::new)
                    }))
                    .unwrap_or_else(|_| Err(other("Background checkpoint verification failed")));
                    CkptResult::StagedVerified { generation, meta, compressed, result: verified }
                }
            };
            if done_tx.send(res).is_err() {
                return;
            }
        }
    })
}

struct CheckpointTransfer {
    ckpt: wire::CheckpointRef,
    retries: u8,
}

enum WsSlot {
    Active(crate::world_ws::WsClient),
    KickedCanvas {
        canvas: CanvasId,
        epoch: u64,
    },
    #[cfg(test)]
    TestSubscribed {
        canvas: CanvasId,
        epoch: u64,
        sent: Arc<Mutex<Vec<wire::WsClientFrame>>>,
    },
}

impl WsSlot {
    fn is_canvas_subscribed(&self, canvas: CanvasId, epoch: u64) -> bool {
        match self {
            Self::Active(ws) => ws.is_canvas_subscribed(canvas, epoch),
            Self::KickedCanvas { .. } => false,
            #[cfg(test)]
            Self::TestSubscribed { canvas: c, epoch: e, .. } => *c == canvas && *e == epoch,
        }
    }

    fn send_presence(&self, frame: wire::WsClientFrame) {
        match self {
            Self::Active(ws) => ws.send_presence(frame),
            Self::KickedCanvas { .. } => {}
            #[cfg(test)]
            Self::TestSubscribed { sent, .. } => {
                sent.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(frame);
            }
        }
    }
}

struct Coordinator {
    auth_fence: Arc<AuthFence>,
    auth_ticket: u64,
    queue: WorldOutbox,
    access: Option<WorldAccess>,
    lease: Option<Activation>,
    generation: u64,
    replicas: BTreeMap<CanvasId, WorldReplica>,
    pending_cache: HashMap<CanvasId, Vec<WorldOp>>,
    single_op_remaining: HashMap<CanvasId, usize>,
    checkpoint_transfers: BTreeMap<CanvasId, CheckpointTransfer>,
    verifying_checkpoints: BTreeMap<CanvasId, wire::CheckpointRef>,
    history_backfills: BTreeMap<CanvasId, HistoryBackfill>,
    ckpt_jobs_out: VecDeque<CkptJob>,
    selected: Option<CanvasId>,
    requests: VecDeque<(u64, Action)>,
    recovery_resume: BTreeMap<CanvasId, RecoveryResume>,
    outbound: VecDeque<Event>,
    inflight: bool,
    next_poll: Instant,
    network_after: Instant,
    retry_failures: u32,
    retry_jitter_seq: u64,
    cached_directory: Option<Option<CanvasId>>,
    directory_start: Option<u64>,
    directory_scan: Option<directory::Scan>,
    presence: presence::Lane,
    ws: Option<WsSlot>,
    ws_stopped: bool,
    patch_cache: Arc<Mutex<patch::PatchBlobCache>>,
    patch_lane: patch::PatchTransferLane,
    ui_wakeup: crate::WakeupNotifier,
}
mod directory;
pub(crate) mod patch;
mod presence;
struct RecoveryResume {
    sequence: u64,
    refreshed: bool,
}
struct HistoryBackfill {
    sequence: u64,
    target_revision: u64,
    next_after: u64,
    events: Vec<AcceptedOp>,
}
struct PendingUploadPlan {
    ready: Option<(u64, Action)>,
    fallback_incomplete: Option<CanvasId>,
}
impl Coordinator {
    fn lease(&self) -> Result<&Activation> {
        self.lease.as_ref().ok_or_else(|| other("Connect to the private service before sharing canvases"))
    }
    fn access(&mut self, sequence: u64, access: Option<WorldAccess>) -> Result<()> {
        if let Some(access) = &access {
            access.check_active()?;
        }
        if self.access == access && (access.is_none() || self.lease.is_some()) {
            // Redundant handoffs acknowledge their own sequence without losing
            // pending local durability acknowledgments or resetting the queue.
            let mut cache = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.set_ticket(access.is_some().then_some(self.auth_ticket));
            drop(cache);
            self.outbound.push_back(Event::Activated { sequence, scope: access.as_ref().map(|value| value.scope.clone()) });
            return Ok(());
        }
        self.generation = self.generation.checked_add(1).ok_or(Error::Busy)?;
        self.queue.sign_out()?;
        self.lease = None;
        self.replicas.clear();
        self.pending_cache.clear();
        self.single_op_remaining.clear();
        self.checkpoint_transfers.clear();
        self.verifying_checkpoints.clear();
        self.history_backfills.clear();
        self.ckpt_jobs_out.clear();
        self.selected = None;
        self.requests.clear();
        self.recovery_resume.clear();
        self.outbound.retain(|event| matches!(event, Event::Saved { .. } | Event::ViewSaved { .. }));
        self.cached_directory = None;
        self.directory_start = None;
        self.directory_scan = None;
        self.ws = None;
        self.ws_stopped = false;
        self.patch_lane.clear();
        self.invalidate_presence()?;
        self.access = access;
        {
            let mut cache = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.reset(self.access.is_some().then_some(self.auth_ticket));
        }
        if let Some(access) = &self.access {
            self.lease = Some(self.queue.activate(access.scope.clone())?);
            self.outbound.push_back(Event::Activated { sequence, scope: Some(access.scope.clone()) });
            self.cached_directory = Some(None);
            self.directory_start = Some(0);
            self.requests.push_back((0, Action::List { after: None, limit: wire::MAX_PAGE }));
        } else {
            self.outbound.push_back(Event::Activated { sequence, scope: None });
        }
        self.network_after = Instant::now();
        self.retry_failures = 0;
        Ok(())
    }
    fn cached_directory_page(&mut self) -> Result<()> {
        let Some(after) = self.cached_directory.take() else { return Ok(()) };
        let page = self.queue.cached_summaries(self.lease()?, after, wire::MAX_PAGE as usize)?;
        self.cached_directory = page.next.map(Some);
        self.outbound.push_back(Event::CachedCanvases { items: page.items });
        Ok(())
    }
    fn preflight_and_commit_world_op(
        &mut self,
        canvas: CanvasId,
        sequence: u64,
        action: &Edit,
        events: Option<&SyncSender<Stamped<Event>>>,
        enqueue: impl FnOnce(&mut WorldOutbox, &Activation, &Mutex<patch::PatchBlobCache>) -> Result<WorldOp>,
    ) -> Result<()> {
        let lease = self.lease()?.clone();
        if self.selected != Some(canvas) {
            return Err(other("Wait for the selected canvas history to finish loading"));
        }
        self.ensure_pending_cached(&lease, canvas)?;
        let Some(replica) = self.replicas.get(&canvas) else {
            return Err(other("Wait for the selected canvas history to finish loading"));
        };
        let world = replica.accepted();
        if world.import_origin.as_ref().is_some_and(|origin| world.revision < origin.source_revision) {
            return Err(other("Wait for the selected canvas history to finish loading"));
        }
        let pending = self.pending_cache.get(&canvas).map_or(&[][..], Vec::as_slice);
        if let Some(violation) = patch::target_layer_lock_violation_with_pending(world, pending, action) {
            let message = match violation {
                patch::LayerLockViolation::Locked(_) => "That layer is locked; unlock it or choose another layer to continue",
                patch::LayerLockViolation::AlphaLocked(_) => "Transparent pixels are locked on that layer; unlock Alpha Lock or paint with preserve_alpha",
            };
            return Err(Error::Rejected { code: "layer_locked".into(), message: message.into() });
        }
        let Some((grant_epoch, _)) = self.queue.cached_grant(&lease, canvas)? else {
            return Err(other("Wait for the selected canvas history to finish loading"));
        };
        if grant_epoch != replica.info().epoch {
            return Err(other("Wait for the selected canvas history to finish loading"));
        }
        let operation = enqueue(&mut self.queue, &lease, &self.patch_cache)?;
        if let Some(cached) = self.pending_cache.get_mut(&canvas) {
            cached.push(operation.clone());
        } else {
            self.ensure_pending_cached(&lease, canvas)?;
        }
        self.outbound.push_back(Event::Saved { sequence, operation });
        // Deliver durable local Event::Saved immediately before rebuilding optimistic display!
        if let Some(events) = events {
            self.flush_outbound(events);
        }
        self.publish(canvas)
    }

    fn handle_edit_command(
        &mut self,
        canvas: CanvasId,
        id: Option<OpId>,
        action: Edit,
        sequence: u64,
        events: Option<&SyncSender<Stamped<Event>>>,
    ) -> Result<()> {
        if matches!(action, Edit::AddPatch { .. }) {
            return Err(other("Use add_patch to enqueue raster patches with their local PNG assets"));
        }
        let action_check = action.clone();
        self.preflight_and_commit_world_op(canvas, sequence, &action_check, events, |queue, lease, _| {
            if let Edit::PlaceMedia { media } = &action {
                media.validate().map_err(other)?;
                if matches!(media.provenance.source, photocraft_scene::shared::media::MediaSource::Gallery { room: None, .. }) {
                    return Err(other("Prepare the authorized gallery source before placing media"));
                }
            }
            match id {
                Some(op_id) => queue.enqueue_with_id(lease, canvas, op_id, action),
                None => queue.enqueue(lease, canvas, action),
            }
        })
    }

    fn handle_add_patch_command(
        &mut self,
        canvas: CanvasId,
        id: Option<OpId>,
        patch: Box<RasterPatch>,
        blobs: Vec<(AssetHash, Vec<u8>)>,
        sequence: u64,
        events: Option<&SyncSender<Stamped<Event>>>,
    ) -> Result<()> {
        let action_check = Edit::AddPatch { patch: patch.clone() };
        self.preflight_and_commit_world_op(canvas, sequence, &action_check, events, |queue, lease, patch_cache| {
            let operation = match id {
                Some(op_id) => queue.enqueue_patch_with_id(lease, canvas, op_id, *patch, blobs.clone())?,
                None => queue.enqueue_patch(lease, canvas, *patch, blobs.clone())?,
            };
            let mut cache = patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for (asset_hash, bytes) in blobs {
                cache.insert(canvas, asset_hash, Arc::new(bytes));
            }
            Ok(operation)
        })
    }

    #[cfg(test)]
    fn command(&mut self, sequence: u64, command: Command) -> Result<()> {
        self.command_with_events(sequence, command, None)
    }
    fn command_with_events(&mut self, sequence: u64, command: Command, events: Option<&SyncSender<Stamped<Event>>>) -> Result<()> {
        match command {
            Command::Relocate { .. } => Err(other("Endpoint relocation requires the verified native coordinator")),
            Command::Access(access) => self.access(sequence, access),
            Command::Request(action) => {
                self.lease()?;
                if matches!(action, Action::Presence { .. } | Action::Peers { .. }) {
                    self.presence_enqueue(sequence, action);
                    return Ok(());
                }
                if matches!(action, Action::PresenceOpen { .. } | Action::PresenceUpdate { .. } | Action::PresenceRead { .. }) {
                    return Err(other("Presence streams are managed by the native worker"));
                }
                if self.requests.len() >= 32 {
                    return Err(Error::Busy);
                }
                if matches!(
                    action,
                    Action::Append { .. }
                        | Action::AppendBatch { .. }
                        | Action::UploadPatchChunk { .. }
                        | Action::RemixGame { .. }
                        | Action::RemixCanvas { .. }
                        | Action::RemixStroke { .. }
                ) {
                    return Err(other("Drawing operations must be durably enqueued before upload"));
                }
                self.directory_request(sequence, &action);
                self.requests.push_back((sequence, action));
                Ok(())
            }
            Command::Open(canvas) => {
                let lease = self.lease()?.clone();
                self.invalidate_presence()?;
                self.selected = Some(canvas);
                if let Some(world) = self.queue.load_snapshot(&lease, canvas)?
                    && let Some((epoch, _)) = self.queue.cached_grant(&lease, canvas)?
                    && world.import_origin.as_ref().is_none_or(|origin| world.revision >= origin.source_revision)
                {
                    let info = wire::CanvasSummary {
                        import_origin: world.import_origin.clone(),
                        canvas,
                        owner: world.owner,
                        name: world.name.clone(),
                        initial_name: world.initial_name().to_owned(),
                        revision: world.revision,
                        epoch,
                        updated_ms: 0,
                    };
                    self.replicas.insert(canvas, WorldReplica::open(info, Some(world))?);
                    self.ensure_pending_cached(&lease, canvas)?;
                    self.publish(canvas)?;
                }
                self.requests.push_front((sequence, Action::Info { canvas }));
                Ok(())
            }
            Command::LoadFullHistory(canvas) => self.handle_load_full_history(canvas, sequence),
            Command::Edit { canvas, action } => self.handle_edit_command(canvas, None, action, sequence, events),
            Command::EditWithId { canvas, id, action } => self.handle_edit_command(canvas, Some(id), action, sequence, events),
            Command::AddPatch { canvas, patch, blobs } => self.handle_add_patch_command(canvas, None, patch, blobs, sequence, events),
            Command::AddPatchWithId { canvas, id, patch, blobs } => self.handle_add_patch_command(canvas, Some(id), patch, blobs, sequence, events),
            Command::ReadPatchBlob { canvas, hash } => {
                let lease = self.lease()?.clone();
                self.patch_lane.failed_downloads.remove(&(canvas, hash));
                let cached = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(canvas, hash);
                if let Some(bytes) = cached {
                    self.outbound.push_back(Event::PatchBlob { sequence, canvas, hash, bytes });
                    return Ok(());
                }
                if let Some(bytes) = self.queue.load_patch_blob(&lease, canvas, hash)? {
                    let bytes = Arc::new(bytes);
                    self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(canvas, hash, Arc::clone(&bytes));
                    self.outbound.push_back(Event::PatchBlob { sequence, canvas, hash, bytes });
                    return Ok(());
                }
                if !self.patch_lane.enqueue_download(sequence, canvas, hash, true) {
                    return Err(Error::Busy);
                }
                Ok(())
            }
            Command::SaveView { canvas, state } => {
                let lease = self.lease()?.clone();
                self.queue.save_view(&lease, canvas, &state)?;
                self.on_viewer_active_layer_changed(canvas, state.active_layer);
                self.outbound.push_back(Event::ViewSaved { sequence, canvas });
                Ok(())
            }
            Command::RecoveryPage { after, limit } => {
                let page = self.queue.recovery_page(self.lease()?, after, limit)?;
                self.outbound.push_back(Event::RecoveryPage { sequence, page });
                Ok(())
            }
            Command::ResumeRecovery { canvas } => {
                self.lease()?;
                if self.selected != Some(canvas) || !self.replicas.contains_key(&canvas) {
                    return Err(other("Open the affected canvas before resuming new edits"));
                }
                if self.recovery_resume.contains_key(&canvas) || self.requests.len() >= 32 {
                    return Err(Error::Busy);
                }
                self.recovery_resume.insert(canvas, RecoveryResume { sequence, refreshed: false });
                self.requests.push_front((sequence, Action::Info { canvas }));
                self.network_after = Instant::now();
                Ok(())
            }
            Command::Retry => {
                self.patch_lane.failed_downloads.clear();
                self.network_after = Instant::now();
                self.next_poll = Instant::now();
                self.retry_failures = 0;
                Ok(())
            }
        }
    }
    fn ensure_pending_cached(&mut self, lease: &Activation, canvas: CanvasId) -> Result<()> {
        if !self.pending_cache.contains_key(&canvas) {
            let ops = self.queue.pending_for_canvas(lease, canvas)?;
            self.pending_cache.insert(canvas, ops);
        }
        Ok(())
    }
    fn remove_pending_cached(&mut self, canvas: CanvasId, id: OpId) {
        if let Some(ops) = self.pending_cache.get_mut(&canvas) {
            if ops.first().is_some_and(|op| op.id == id) {
                ops.remove(0);
            } else {
                ops.retain(|op| op.id != id);
            }
        }
    }
    fn flush_outbound(&mut self, events: &SyncSender<Stamped<Event>>) -> bool {
        let mut sent_any = false;
        while let Some(event) = self.outbound.pop_front() {
            match events.try_send(Stamped { ticket: self.auth_ticket, value: event }) {
                Ok(()) => {
                    sent_any = true;
                }
                Err(mpsc::TrySendError::Full(event)) => {
                    self.outbound.push_front(event.value);
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        if sent_any {
            self.ui_wakeup.wake();
        }
        true
    }
    fn publish(&mut self, canvas: CanvasId) -> Result<()> {
        let lease = self.lease()?.clone();
        if !self.replicas.contains_key(&canvas) {
            return Ok(());
        }
        self.ensure_pending_cached(&lease, canvas)?;
        let Some(replica) = self.replicas.get(&canvas) else { return Ok(()) };
        let info = replica.info().clone();
        let pending = self.pending_cache.get(&canvas).map_or(&[][..], Vec::as_slice);
        let pending_count = pending.len();
        let canonical = replica.accepted_arc();
        let (display, notice) = if pending.is_empty() {
            (Arc::clone(&canonical), None)
        } else {
            match replica.with_pending(lease.scope().profile, pending) {
                Ok(world) => (Arc::new(world), None),
                Err(error) => (canonical.clone(), Some(format!("Saved offline edits need recovery before preview: {error}"))),
            }
        };
        let view = self.queue.load_view(&lease, canvas)?;
        self.warm_and_queue_patch_blobs(&lease, canvas, &canonical, &display)?;
        // Replace stale presentation snapshots, but retain every durable save/error acknowledgment.
        self.outbound.retain(|event| !matches!(event,Event::State {info,..} if info.canvas==canvas));
        self.outbound.push_back(Event::State { info, canonical, display, pending: pending_count, view, notice });
        Ok(())
    }
    fn warm_and_queue_patch_blobs(&mut self, lease: &Activation, canvas: CanvasId, canonical: &WorldState, display: &WorldState) -> Result<()> {
        if display.patches.is_empty() {
            return Ok(());
        }
        for (patch_id, shared) in &display.patches {
            let is_canonical = canonical.patches.contains_key(patch_id);
            for (asset_hash, _) in shared.patch.asset_hashes() {
                if self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(canvas, asset_hash) {
                    continue;
                }
                if let Some(bytes) = self.queue.load_patch_blob(lease, canvas, asset_hash)? {
                    self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(canvas, asset_hash, Arc::new(bytes));
                } else if is_canonical && !self.patch_lane.failed_downloads.contains(&(canvas, asset_hash)) {
                    let _ = self.patch_lane.enqueue_download(0, canvas, asset_hash, false);
                }
            }
        }
        Ok(())
    }
    fn handle_load_full_history(&mut self, canvas: CanvasId, sequence: u64) -> Result<()> {
        let lease = self.lease()?.clone();
        if self.replicas.get(&canvas).is_some_and(|replica| replica.accepted().has_full_history()) {
            return self.publish(canvas);
        }
        if let Some(full) = self.queue.load_full_snapshot(&lease, canvas)?
            && full.has_full_history()
        {
            if let Some(existing) = self.replicas.get(&canvas) {
                if full.revision >= existing.accepted().revision {
                    let info = existing.info().clone();
                    self.replicas.insert(canvas, WorldReplica::open(info, Some(full))?);
                    return self.publish(canvas);
                }
            } else if let Some((epoch, _)) = self.queue.cached_grant(&lease, canvas)? {
                let info = wire::CanvasSummary {
                    import_origin: full.import_origin.clone(),
                    canvas,
                    owner: full.owner,
                    name: full.name.clone(),
                    initial_name: full.initial_name().to_owned(),
                    revision: full.revision,
                    epoch,
                    updated_ms: 0,
                };
                self.replicas.insert(canvas, WorldReplica::open(info, Some(full))?);
                return self.publish(canvas);
            }
        }
        let Some(replica) = self.replicas.get(&canvas) else {
            return Err(other("Open this canvas before loading earlier history"));
        };
        let target_revision = replica.accepted().base_revision();
        if target_revision == 0 {
            return self.publish(canvas);
        }
        if self.history_backfills.contains_key(&canvas) {
            return Ok(());
        }
        self.history_backfills.insert(canvas, HistoryBackfill { sequence, target_revision, next_after: 0, events: Vec::new() });
        self.requests.push_front((0, Action::Events { canvas, after: 0, through: Some(target_revision), limit: wire::MAX_PAGE }));
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn handle_history_backfill_page(
        &mut self,
        lease: &Activation,
        canvas: CanvasId,
        after: u64,
        through: Option<u64>,
        events: &[AcceptedOp],
        resp_through: u64,
        next: Option<u64>,
    ) -> Result<bool> {
        let matches_active = self
            .history_backfills
            .get(&canvas)
            .is_some_and(|bf| through == Some(bf.target_revision) && resp_through == bf.target_revision && after == bf.next_after);
        if !matches_active {
            return Ok(false);
        }
        let Some(mut bf) = self.history_backfills.remove(&canvas) else {
            return Ok(false);
        };
        if events.len() > wire::MAX_PAGE as usize {
            self.outbound.push_back(Event::Error { sequence: bf.sequence, message: "Service returned an oversized history page for review.".into() });
            return Ok(true);
        }
        for event in events {
            let expected = bf.next_after.saturating_add(1);
            if event.revision != expected || event.op.canvas != canvas || expected > bf.target_revision || event.op.validate().is_err() {
                self.outbound.push_back(Event::Error { sequence: bf.sequence, message: "Service returned an invalid history page for review.".into() });
                return Ok(true);
            }
            bf.next_after = expected;
            bf.events.push(event.clone());
        }
        if bf.next_after < bf.target_revision {
            if events.is_empty() || next != Some(bf.next_after) {
                self.outbound.push_back(Event::Error { sequence: bf.sequence, message: "Service returned an incomplete history page for review.".into() });
                return Ok(true);
            }
            let next_after = bf.next_after;
            let target = bf.target_revision;
            self.history_backfills.insert(canvas, bf);
            self.requests.push_front((0, Action::Events { canvas, after: next_after, through: Some(target), limit: wire::MAX_PAGE }));
            return Ok(true);
        }
        if let Err(error) = self.queue.backfill_prefix_events(lease, canvas, &bf.events) {
            self.outbound.push_back(Event::Error { sequence: bf.sequence, message: error.to_string() });
            return Ok(true);
        }
        if let Some(full) = self.queue.load_full_snapshot(lease, canvas)?
            && full.has_full_history()
            && let Some(existing) = self.replicas.get(&canvas)
            && full.revision >= existing.accepted().revision
        {
            let info = existing.info().clone();
            self.replicas.insert(canvas, WorldReplica::open(info, Some(full))?);
            self.publish(canvas)?;
        }
        Ok(true)
    }
    fn ready(&mut self, canvas: CanvasId) -> Result<()> {
        let lease = self.lease()?.clone();
        let Some(replica) = self.replicas.get(&canvas) else { return Ok(()) };
        if !replica.complete() {
            return Ok(());
        }
        let info = replica.info().clone();
        let next_seq = replica.accepted().next_sequence(lease.scope().device).map_err(other)?;
        self.queue.grant(&lease, canvas, info.epoch, next_seq)?;
        self.queue.append_accepted_events(&lease, &info, &[], None)?;
        self.ensure_pending_cached(&lease, canvas)?;
        let acknowledged = {
            let Some(replica) = self.replicas.get(&canvas) else { return Ok(()) };
            self.pending_cache
                .get(&canvas)
                .map(|ops| ops.iter().filter_map(|op| replica.accepted().receipt(op.id).map(|accepted| (op.clone(), accepted.clone()))).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        for (op, accepted) in acknowledged {
            let queued = self.queue.wrap_queued(&lease, op);
            self.queue.acknowledge(&queued, &accepted)?;
            self.remove_pending_cached(canvas, accepted.op.id);
        }
        if self.pending_cache.get(&canvas).is_none_or(Vec::is_empty) {
            self.single_op_remaining.remove(&canvas);
        }
        if self.recovery_resume.get(&canvas).is_some_and(|resume| resume.refreshed)
            && let Some(resume) = self.recovery_resume.remove(&canvas)
        {
            let next =
                self.replicas.get(&canvas).ok_or_else(|| other("Canvas state unavailable"))?.accepted().next_sequence(lease.scope().device).map_err(other)?;
            match self.queue.resume_after_recovery(&lease, canvas, info.epoch, next) {
                Ok(()) => self.outbound.push_back(Event::RecoveryResumed { sequence: resume.sequence, canvas }),
                Err(error) => self.outbound.push_back(Event::Error { sequence: resume.sequence, message: error.to_string() }),
            }
        }
        self.publish(canvas)
    }
    fn handle_rejected_reply_error(&mut self, lease: &crate::world_queue::Activation, action: &Action, code: &str) -> Result<bool> {
        let canvas = match action {
            Action::Append { operation } | Action::RemixGame { operation, .. } | Action::RemixCanvas { operation, .. } | Action::RemixStroke { operation } => {
                Some(operation.canvas)
            }
            Action::AppendBatch { operations } => operations.first().map(|op| op.canvas),
            Action::Info { canvas }
            | Action::Events { canvas, .. }
            | Action::CheckpointMeta { canvas }
            | Action::CheckpointChunk { canvas, .. }
            | Action::UploadPatchChunk { canvas, .. } => Some(*canvas),
            _ => None,
        };
        let Some(canvas) = canvas else {
            return Ok(false);
        };
        let source_rejected = code == "unauthorized" && matches!(action, Action::RemixGame { .. } | Action::RemixCanvas { .. } | Action::RemixStroke { .. });
        if code == "unauthorized" && !source_rejected {
            self.queue.revoke(lease, canvas)?;
            self.replicas.remove(&canvas);
            self.pending_cache.remove(&canvas);
            self.single_op_remaining.remove(&canvas);
            self.checkpoint_transfers.remove(&canvas);
            self.history_backfills.remove(&canvas);
            self.patch_lane.remove_canvas(canvas);
            self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_canvas(canvas);
            if self.selected == Some(canvas) {
                self.selected = None;
                self.invalidate_presence()?;
            }
            self.outbound.push_back(Event::Revoked { canvas });
        } else if code == "conflict" && matches!(action, Action::CheckpointChunk { .. }) {
            // Server rotated the pinned checkpoint mid-transfer: discard stale stage and re-fetch meta (bounded).
            let _ = self.queue.clear_checkpoint_stage(lease, canvas);
            let retries = self.checkpoint_transfers.get(&canvas).map_or(0, |t| t.retries).saturating_add(1);
            if retries <= MAX_CHECKPOINT_RETRIES {
                if let Some(transfer) = self.checkpoint_transfers.get_mut(&canvas) {
                    transfer.retries = retries;
                }
                self.requests.push_front((0, Action::CheckpointMeta { canvas }));
                return Ok(true);
            }
            self.checkpoint_transfers.remove(&canvas);
            if let Some(replica) = self.replicas.get(&canvas) {
                self.requests.push_front((
                    0,
                    Action::Events { canvas, after: replica.accepted().revision, through: Some(replica.info().revision), limit: wire::MAX_PAGE },
                ));
                return Ok(true);
            }
        } else if matches!(code, "invalid" | "limit")
            && let Action::UploadPatchChunk { hash, .. } = action
        {
            self.ensure_pending_cached(lease, canvas)?;
            let matching = self.pending_cache.get(&canvas).and_then(|ops| {
                ops.iter().find(|op| matches!(&op.action, Edit::AddPatch { patch } if patch.asset_hashes().iter().any(|(h, _)| h == hash))).cloned()
            });
            if let Some(op) = matching {
                let queued = self.queue.wrap_queued(lease, op);
                let reason = if code == "invalid" { RecoveryReason::Invalid } else { RecoveryReason::Conflict };
                self.queue.reject(&queued, reason)?;
                self.pending_cache.remove(&canvas);
                self.single_op_remaining.remove(&canvas);
                self.publish(canvas)?;
                self.requests.push_front((0, Action::Info { canvas }));
            }
        } else if matches!(code, "conflict" | "invalid" | "layer_locked" | "limit")
            && let Action::AppendBatch { operations } = action
            && operations.len() > 1
        {
            // HIC-11: Do not quarantine the whole batch on partial failure.
            // Drain these operations individually with no backoff so valid prefix commits
            // and only the offending operation enters quarantine.
            self.single_op_remaining.insert(canvas, operations.len());
            return Ok(true);
        } else if (source_rejected || matches!(code, "conflict" | "invalid" | "layer_locked" | "limit"))
            && let Some(operation) = match action {
                Action::Append { operation }
                | Action::RemixGame { operation, .. }
                | Action::RemixCanvas { operation, .. }
                | Action::RemixStroke { operation } => Some(operation),
                Action::AppendBatch { operations } => operations.first(),
                _ => None,
            }
        {
            self.ensure_pending_cached(lease, canvas)?;
            if let Some(op) = self.pending_cache.get(&canvas).and_then(|ops| ops.iter().find(|op| op.id == operation.id).cloned()) {
                let queued = self.queue.wrap_queued(lease, op);
                let reason = if code == "layer_locked" { RecoveryReason::LayerLocked } else { RecoveryReason::Conflict };
                self.queue.reject(&queued, reason)?;
                self.pending_cache.remove(&canvas);
                self.single_op_remaining.remove(&canvas);
                self.publish(canvas)?;
                // A remix requires both source and destination access.
                // Only an independent destination Info failure proves
                // destination membership was removed.
                self.requests.push_front((0, Action::Info { canvas }));
            }
        } else {
            self.pending_cache.remove(&canvas);
        }
        Ok(false)
    }

    fn handle_reply_error(&mut self, lease: &crate::world_queue::Activation, action: &Action, sequence: u64, error: Error) -> Result<()> {
        if matches!(action, Action::List { .. }) {
            self.directory_scan = None;
        }
        if let Action::UploadPatchChunk { .. } = action {
            self.patch_lane.active_upload = None;
        }
        if let Action::FetchMedia { canvas, hash, .. } = action
            && self.patch_lane.active_download.as_ref().is_some_and(|d| d.canvas == *canvas && d.hash == *hash)
            && let Some(active) = self.patch_lane.active_download.take()
        {
            if matches!(&error, Error::Rejected { code, .. } if matches!(code.as_str(), "unauthorized" | "invalid" | "conflict" | "limit")) {
                self.patch_lane.failed_downloads.insert((*canvas, *hash));
            }
            let message = error.to_string();
            for waiter in active.sequences {
                if waiter != sequence {
                    self.outbound.push_back(Event::Error { sequence: waiter, message: message.clone() });
                }
            }
        }
        if let Error::Rejected { code, .. } = &error
            && self.handle_rejected_reply_error(lease, action, code)?
        {
            return Ok(());
        }
        if let Action::CheckpointMeta { canvas } | Action::CheckpointChunk { canvas, .. } = action {
            self.checkpoint_transfers.remove(canvas);
        }
        self.fail_history_backfill_for_action(action, sequence, &error);
        self.fail_resume_for_action(action, sequence, &error.to_string());
        if !Self::is_terminal_error(&error) {
            let delay = self.next_transient_backoff(sequence);
            self.network_after = Instant::now() + delay;
        }
        Err(error)
    }

    fn handle_accepted_batch(&mut self, lease: &crate::world_queue::Activation, operations: &[WorldOp], events: &[AcceptedOp]) -> Result<()> {
        let Some(first) = operations.first() else {
            return Err(other("Service acknowledged an empty canvas operation batch"));
        };
        if events.len() != operations.len() || events.iter().zip(operations.iter()).any(|(ev, op)| ev.op != *op) {
            return Err(other("Service acknowledged different canvas content; local edits retained"));
        }
        let canvas = first.canvas;
        for (operation, event) in operations.iter().zip(events.iter()) {
            self.presence_committed(operation, event.revision);
        }
        self.ensure_pending_cached(lease, canvas)?;
        let matching_queued: Vec<Option<crate::world_queue::QueuedOperation>> = {
            let pending = self.pending_cache.get(&canvas);
            operations
                .iter()
                .map(|operation| pending.and_then(|ops| ops.iter().find(|op| op.id == operation.id).cloned()).map(|op| self.queue.wrap_queued(lease, op)))
                .collect()
        };
        let contiguous = {
            let replica = self.replicas.get_mut(&canvas).ok_or_else(|| other("Canvas changed before upload finished"))?;
            replica.append_contiguous_batch(events)?
        };
        if contiguous {
            let (next_seq, info, accepted_rev, world) = {
                let replica = self.replicas.get(&canvas).ok_or_else(|| other("Canvas changed before upload finished"))?;
                (
                    replica.accepted().next_sequence(lease.scope().device).map_err(other)?,
                    replica.info().clone(),
                    replica.accepted().revision,
                    replica.accepted_arc(),
                )
            };
            let ckpt_trigger = self.queue.commit_contiguous_accepted_batch(lease, &info, events, &matching_queued, next_seq)?;
            for event in events {
                self.remove_pending_cached(canvas, event.op.id);
            }
            if let Some((ckpt_rev, chain_hash)) = ckpt_trigger
                && accepted_rev == ckpt_rev
            {
                self.ckpt_jobs_out.push_back(CkptJob::CompressLocal { generation: self.generation, canvas, world, chain_hash });
            }
            if self.recovery_resume.get(&canvas).is_some_and(|resume| resume.refreshed) {
                self.ready(canvas)?;
            } else {
                self.publish(canvas)?;
            }
        } else {
            let ackable: Vec<bool> = {
                let replica = self.replicas.get(&canvas).ok_or_else(|| other("Canvas changed before upload finished"))?;
                let accepted = replica.accepted();
                let base_rev = accepted.base_revision();
                events.iter().map(|ev| ev.revision <= base_rev || accepted.receipt(ev.op.id) == Some(ev)).collect()
            };
            let mut acked_any = false;
            for ((event, queued), can_ack) in events.iter().zip(matching_queued).zip(ackable) {
                if can_ack && let Some(queued) = queued {
                    self.queue.acknowledge(&queued, event)?;
                    self.remove_pending_cached(canvas, event.op.id);
                    acked_any = true;
                }
            }
            if acked_any {
                self.publish(canvas)?;
            }
            // Catch up only when noncontiguous: missing peer events exist between local head and accepted revisions.
            self.requests.push_front((0, Action::Info { canvas }));
        }
        Ok(())
    }

    fn is_terminal_error(error: &Error) -> bool {
        match error {
            Error::Credentials(_) => true,
            Error::Rejected { code, .. } => !matches!(code.as_str(), "unavailable" | "busy" | "rate_limited" | "timeout"),
            Error::Unavailable | Error::Busy | Error::Storage(_) | Error::Invalid(_) => false,
        }
    }

    fn next_transient_backoff(&mut self, sequence: u64) -> Duration {
        let attempt = self.retry_failures;
        self.retry_failures = self.retry_failures.saturating_add(1);
        self.retry_jitter_seq = self.retry_jitter_seq.wrapping_add(1);
        let base_ms: u64 = match attempt {
            0 => 250,
            1 => 500,
            _ => 2_000,
        };
        let mut x = self.generation.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ sequence.wrapping_mul(0xBF58_476D_1CE4_E5B9)
            ^ u64::from(attempt).wrapping_mul(0x94D0_49BB_1331_11EB)
            ^ self.retry_jitter_seq;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        let pct = 80 + (x % 41);
        Duration::from_millis(base_ms.saturating_mul(pct) / 100)
    }

    fn reply(&mut self, reply: Reply) -> Result<()> {
        self.inflight = false;
        if reply.generation != self.generation {
            return Ok(());
        }
        let lease = self.lease()?.clone();
        self.queue.ensure_current(&lease)?;
        let response = match reply.result {
            Ok(response) => response,
            Err(error) => return self.handle_reply_error(&lease, &reply.action, reply.sequence, error),
        };
        match (&reply.action, &response) {
            (Action::List { after, limit }, Response::Canvases { items, next }) => self.directory_page(reply.sequence, *after, *limit, items, *next)?,
            (Action::List { .. }, _) => {
                self.directory_scan = None;
                return Err(other("Service returned an incompatible canvas directory"));
            }
            (
                Action::Create { .. }
                | Action::Info { .. }
                | Action::Accept { .. }
                | Action::AcceptCode { .. }
                | Action::RestoreOriginal { .. }
                | Action::ImportBegin { .. }
                | Action::ImportCommit { .. },
                Response::Canvas { info },
            ) => {
                if matches!(&reply.action, Action::Create {canvas,..} | Action::Info {canvas} | Action::Accept { canvas, .. } | Action::RestoreOriginal { canvas, .. } | Action::ImportBegin { new_canvas: canvas, .. } if *canvas != info.canvas)
                {
                    return Err(other("Service returned a different canvas"));
                }
                if matches!(reply.action, Action::ImportBegin { .. } | Action::ImportCommit { .. }) && info.owner != lease.scope().profile {
                    return Err(other("Imported canvas has a different owner"));
                }
                let unchanged = self.replicas.get(&info.canvas).is_some_and(|replica| replica.complete() && replica.info() == info);
                if matches!(reply.action, Action::Info { .. })
                    && let Some(resume) = self.recovery_resume.get_mut(&info.canvas)
                    && resume.sequence == reply.sequence
                {
                    resume.refreshed = true;
                }
                let old_epoch = self.replicas.get(&info.canvas).map(|r| r.info().epoch);
                if let Some(replica) = self.replicas.get_mut(&info.canvas) {
                    replica.update_info(info.clone())?;
                    if old_epoch != Some(info.epoch) {
                        self.pending_cache.remove(&info.canvas);
                        self.single_op_remaining.remove(&info.canvas);
                    }
                } else {
                    let cached = self.queue.load_snapshot(&lease, info.canvas)?;
                    self.replicas.insert(info.canvas, WorldReplica::open(info.clone(), cached)?);
                    self.ensure_pending_cached(&lease, info.canvas)?;
                }
                self.directory_refreshed(info.canvas);
                self.presence_verified(info.canvas);
                let Some(replica) = self.replicas.get(&info.canvas) else { return Err(other("Canvas state unavailable")) };
                if !replica.complete() {
                    let gap = info.revision.saturating_sub(replica.accepted().revision);
                    if self.verifying_checkpoints.contains_key(&info.canvas) {
                        // Off-thread staged checkpoint verification in progress; avoid duplicate download.
                    } else if gap >= CHECKPOINT_CATCHUP_GAP && !self.checkpoint_transfers.contains_key(&info.canvas) {
                        self.requests.push_front((0, Action::CheckpointMeta { canvas: info.canvas }));
                    } else {
                        self.requests.push_front((
                            0,
                            Action::Events { canvas: info.canvas, after: replica.accepted().revision, through: Some(info.revision), limit: wire::MAX_PAGE },
                        ));
                    }
                } else if !unchanged || self.recovery_resume.get(&info.canvas).is_some_and(|resume| resume.refreshed) {
                    self.ready(info.canvas)?;
                }
            }
            (Action::CheckpointMeta { canvas }, Response::CheckpointMeta { checkpoint }) => {
                let Some(replica) = self.replicas.get_mut(canvas) else {
                    return Err(other("Canvas changed before checkpoint metadata arrived"));
                };
                if let Some(ckpt) = checkpoint
                    && ckpt.validate().is_ok()
                    && ckpt.canvas == *canvas
                    && ckpt.revision > replica.accepted().revision
                    && ckpt.revision <= replica.info().revision
                {
                    let received = self.queue.begin_checkpoint_stage(&lease, ckpt)?;
                    let retries = self.checkpoint_transfers.get(canvas).map_or(0, |t| t.retries);
                    if received >= ckpt.compressed_bytes {
                        let info = replica.info().clone();
                        let compressed = self.queue.read_staged_checkpoint_bytes(&lease, &info, ckpt)?;
                        self.checkpoint_transfers.remove(canvas);
                        self.verifying_checkpoints.insert(*canvas, ckpt.clone());
                        self.ckpt_jobs_out.push_back(CkptJob::VerifyStaged { generation: self.generation, meta: Box::new((info, ckpt.clone())), compressed });
                    } else {
                        self.checkpoint_transfers.insert(*canvas, CheckpointTransfer { ckpt: ckpt.clone(), retries });
                        self.requests.push_front((
                            0,
                            Action::CheckpointChunk {
                                canvas: *canvas,
                                revision: ckpt.revision,
                                compressed_sha256: ckpt.compressed_sha256,
                                offset: received,
                                len: wire::CHECKPOINT_CHUNK_BYTES,
                            },
                        ));
                    }
                } else {
                    self.checkpoint_transfers.remove(canvas);
                    self.requests.push_front((
                        0,
                        Action::Events { canvas: *canvas, after: replica.accepted().revision, through: Some(replica.info().revision), limit: wire::MAX_PAGE },
                    ));
                }
            }
            (Action::CheckpointChunk { canvas, .. }, Response::CheckpointChunk { revision, compressed_sha256, offset, bytes, total }) => {
                let matches_pin = self
                    .checkpoint_transfers
                    .get(canvas)
                    .is_some_and(|t| t.ckpt.revision == *revision && t.ckpt.compressed_sha256 == *compressed_sha256 && t.ckpt.compressed_bytes == *total);
                if !matches_pin {
                    return Err(other("Checkpoint chunk does not match active pinned transfer"));
                }
                let received = self.queue.stage_checkpoint_chunk(&lease, *canvas, *revision, *compressed_sha256, *offset, bytes, *total)?;
                if received < *total {
                    self.requests.push_front((
                        0,
                        Action::CheckpointChunk {
                            canvas: *canvas,
                            revision: *revision,
                            compressed_sha256: *compressed_sha256,
                            offset: received,
                            len: wire::CHECKPOINT_CHUNK_BYTES,
                        },
                    ));
                } else {
                    let transfer = self.checkpoint_transfers.remove(canvas).ok_or_else(|| other("Checkpoint transfer missing"))?;
                    let replica = self.replicas.get_mut(canvas).ok_or_else(|| other("Canvas changed before checkpoint completed"))?;
                    let info = replica.info().clone();
                    let compressed = self.queue.read_staged_checkpoint_bytes(&lease, &info, &transfer.ckpt)?;
                    self.verifying_checkpoints.insert(*canvas, transfer.ckpt.clone());
                    self.ckpt_jobs_out.push_back(CkptJob::VerifyStaged { generation: self.generation, meta: Box::new((info, transfer.ckpt)), compressed });
                }
            }
            (Action::Events { canvas, after, through, .. }, Response::Events { events, through: resp_through, next }) => {
                if self.handle_history_backfill_page(&lease, *canvas, *after, *through, events, *resp_through, *next)? {
                    self.retry_failures = 0;
                    return Ok(());
                }
                let replica = self.replicas.get_mut(canvas).ok_or_else(|| other("Canvas changed before event page arrived"))?;
                replica.apply_page(&response)?;
                if let Some((ckpt_rev, chain_hash)) = self.queue.append_accepted_events(&lease, replica.info(), events, None)?
                    && replica.accepted().revision == ckpt_rev
                {
                    let world = replica.accepted_arc();
                    self.ckpt_jobs_out.push_back(CkptJob::CompressLocal { generation: self.generation, canvas: *canvas, world, chain_hash });
                }
                if let Some(after) = next {
                    self.requests.push_front((0, Action::Events { canvas: *canvas, after: *after, through: Some(*resp_through), limit: wire::MAX_PAGE }));
                } else {
                    self.ready(*canvas)?;
                }
            }
            (
                Action::Append { operation } | Action::RemixGame { operation, .. } | Action::RemixCanvas { operation, .. } | Action::RemixStroke { operation },
                Response::Accepted { event },
            ) => {
                if event.op != *operation {
                    return Err(other("Service acknowledged different canvas content; local edit retained"));
                }
                if let Some(remaining) = self.single_op_remaining.get_mut(&operation.canvas) {
                    *remaining = remaining.saturating_sub(1);
                    if *remaining == 0 {
                        self.single_op_remaining.remove(&operation.canvas);
                    }
                }
                self.presence_committed(operation, event.revision);
                self.ensure_pending_cached(&lease, operation.canvas)?;
                let matching_queued = self
                    .pending_cache
                    .get(&operation.canvas)
                    .and_then(|ops| ops.iter().find(|op| op.id == operation.id).cloned())
                    .map(|op| self.queue.wrap_queued(&lease, op));
                let contiguous = {
                    let replica = self.replicas.get_mut(&operation.canvas).ok_or_else(|| other("Canvas changed before upload finished"))?;
                    replica.append_contiguous(event)?
                };
                if contiguous {
                    let (next_seq, info, accepted_rev, world) = {
                        let replica = self.replicas.get(&operation.canvas).ok_or_else(|| other("Canvas changed before upload finished"))?;
                        (
                            replica.accepted().next_sequence(lease.scope().device).map_err(other)?,
                            replica.info().clone(),
                            replica.accepted().revision,
                            replica.accepted_arc(),
                        )
                    };
                    let ckpt_trigger = self.queue.commit_contiguous_accepted(&lease, &info, event, matching_queued.as_ref(), next_seq)?;
                    self.remove_pending_cached(operation.canvas, event.op.id);
                    if let Some((ckpt_rev, chain_hash)) = ckpt_trigger
                        && accepted_rev == ckpt_rev
                    {
                        self.ckpt_jobs_out.push_back(CkptJob::CompressLocal { generation: self.generation, canvas: operation.canvas, world, chain_hash });
                    }
                    if self.recovery_resume.get(&operation.canvas).is_some_and(|resume| resume.refreshed) {
                        self.ready(operation.canvas)?;
                    } else {
                        self.publish(operation.canvas)?;
                    }
                } else {
                    let base_rev =
                        self.replicas.get(&operation.canvas).ok_or_else(|| other("Canvas changed before upload finished"))?.accepted().base_revision();
                    if event.revision <= base_rev
                        && let Some(queued) = matching_queued
                    {
                        self.queue.acknowledge(&queued, event)?;
                        self.remove_pending_cached(operation.canvas, event.op.id);
                        self.publish(operation.canvas)?;
                    }
                    // Catch up only when noncontiguous: missing peer events exist between local head and accepted revision.
                    self.requests.push_front((0, Action::Info { canvas: operation.canvas }));
                }
            }
            (Action::AppendBatch { operations }, Response::AcceptedBatch { events }) => {
                self.handle_accepted_batch(&lease, operations, events)?;
            }
            (Action::AppendBatch { .. }, _) => {
                return Err(other("Service returned an incompatible batch upload response"));
            }
            (
                Action::GetPrefs { canvas } | Action::PutPrefs { canvas, .. },
                Response::Prefs { canvas: got, reviewed_revision, bookmarks, bookmarks_updated_ms },
            ) => {
                if canvas != got {
                    return Err(other("Service returned preferences for another canvas"));
                }
                if *reviewed_revision > i64::MAX as u64 || *bookmarks_updated_ms > i64::MAX as u64 {
                    return Err(other("Invalid canvas preferences bounds"));
                }
                wire::validate_pref_bookmarks(*got, bookmarks).map_err(other)?;
                if let Some(replica) = self.replicas.get(got).filter(|r| r.complete())
                    && let Some(mut viewer) = self.queue.load_view(&lease, *got)?
                {
                    let _ = viewer.merge_remote_prefs(
                        *got,
                        lease.scope().profile,
                        replica.accepted().revision,
                        *reviewed_revision,
                        bookmarks,
                        *bookmarks_updated_ms,
                    )?;
                    let _ = self.queue.save_view(&lease, *got, &viewer);
                }
            }
            (Action::UploadPatchChunk { canvas, hash, total_bytes, .. }, Response::PatchChunk { complete, received_bytes }) => {
                if *received_bytes > *total_bytes {
                    self.patch_lane.active_upload = None;
                    return Err(other("Service returned an out-of-bounds patch upload offset"));
                }
                if *complete {
                    if *received_bytes != *total_bytes {
                        self.patch_lane.active_upload = None;
                        return Err(other("Service completed patch upload with mismatched byte count"));
                    }
                    self.queue.mark_patch_blob_uploaded(&lease, *canvas, *hash)?;
                    self.patch_lane.active_upload = None;
                } else if let Some(active) = self.patch_lane.active_upload.as_mut()
                    && active.canvas == *canvas
                    && active.hash == *hash
                {
                    active.next_offset = *received_bytes;
                }
            }
            (Action::FetchMedia { canvas, hash, offset }, Response::MediaChunk { bytes, total })
                if self.patch_lane.active_download.as_ref().is_some_and(|d| d.canvas == *canvas && d.hash == *hash) =>
            {
                let mut dl = self.patch_lane.active_download.take().ok_or_else(|| other("Patch download state missing"))?;
                if *offset != dl.bytes.len() as u64
                    || *total == 0
                    || *total > MAX_PATCH_RGBA_BYTES
                    || bytes.is_empty()
                    || dl.expected_total.is_some_and(|expected| expected != *total)
                    || (dl.bytes.len() as u64).checked_add(bytes.len() as u64).is_none_or(|end| end > *total)
                {
                    self.patch_lane.failed_downloads.insert((*canvas, *hash));
                    return Err(other("Service returned an invalid patch asset chunk"));
                }
                dl.expected_total = Some(*total);
                dl.bytes.extend_from_slice(bytes);
                if (dl.bytes.len() as u64) < *total {
                    self.patch_lane.active_download = Some(dl);
                } else {
                    if patch::sha256_hex(&dl.bytes) != hash.as_str() {
                        self.patch_lane.failed_downloads.insert((*canvas, *hash));
                        return Err(other("Downloaded patch asset checksum mismatch"));
                    }
                    self.queue.save_patch_blob(&lease, *canvas, *hash, &dl.bytes, true)?;
                    let arc = Arc::new(dl.bytes);
                    self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(*canvas, *hash, Arc::clone(&arc));
                    if dl.sequences.is_empty() {
                        self.outbound.push_back(Event::PatchBlob { sequence: 0, canvas: *canvas, hash: *hash, bytes: arc });
                    } else {
                        for seq in dl.sequences {
                            self.outbound.push_back(Event::PatchBlob { sequence: seq, canvas: *canvas, hash: *hash, bytes: Arc::clone(&arc) });
                        }
                    }
                }
                self.retry_failures = 0;
                return Ok(());
            }
            (Action::Leave { canvas } | Action::Delete { canvas, .. }, Response::Done) => {
                self.queue.revoke(&lease, *canvas)?;
                self.replicas.remove(canvas);
                self.pending_cache.remove(canvas);
                self.single_op_remaining.remove(canvas);
                self.checkpoint_transfers.remove(canvas);
                self.verifying_checkpoints.remove(canvas);
                self.history_backfills.remove(canvas);
                self.patch_lane.remove_canvas(*canvas);
                self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_canvas(*canvas);
                if self.selected == Some(*canvas) {
                    self.selected = None;
                    self.invalidate_presence()?;
                }
                self.outbound.push_back(Event::Revoked { canvas: *canvas });
            }
            _ => {}
        }
        if reply.sequence != 0
            || !matches!(
                reply.action,
                Action::Info { .. }
                    | Action::Events { .. }
                    | Action::CheckpointMeta { .. }
                    | Action::CheckpointChunk { .. }
                    | Action::UploadPatchChunk { .. }
                    | Action::Append { .. }
                    | Action::AppendBatch { .. }
                    | Action::RemixGame { .. }
                    | Action::RemixCanvas { .. }
                    | Action::RemixStroke { .. }
            )
        {
            self.outbound.push_back(Event::Response { sequence: reply.sequence, response });
        }
        self.retry_failures = 0;
        Ok(())
    }
    fn fail_history_backfill_for_action(&mut self, action: &Action, sequence: u64, error: &Error) {
        if let Action::Events { canvas, through: Some(through), .. } = action
            && self.history_backfills.get(canvas).is_some_and(|bf| bf.target_revision == *through)
            && let Some(bf) = self.history_backfills.remove(canvas)
            && bf.sequence != sequence
        {
            let message = if matches!(error, Error::Unavailable) {
                "Connect to the service to load earlier history before reviewing.".to_owned()
            } else {
                error.to_string()
            };
            self.outbound.push_back(Event::Error { sequence: bf.sequence, message });
        }
    }
    fn fail_resume_for_action(&mut self, action: &Action, sequence: u64, message: &str) {
        let canvas = match action {
            Action::Info { canvas } | Action::Events { canvas, .. } | Action::CheckpointMeta { canvas } | Action::CheckpointChunk { canvas, .. } => {
                Some(*canvas)
            }
            _ => None,
        };
        if let Some(canvas) = canvas
            && self.recovery_resume.get(&canvas).is_some_and(|resume| resume.sequence == sequence || resume.refreshed)
            && let Some(resume) = self.recovery_resume.remove(&canvas)
            && resume.sequence != sequence
        {
            self.outbound.push_back(Event::Error { sequence: resume.sequence, message: message.into() });
        }
    }
    fn handle_checkpoint_result(&mut self, done: CkptResult) -> Result<()> {
        match done {
            CkptResult::LocalReady { generation, result } => {
                if generation != self.generation {
                    return Ok(());
                }
                let Ok(lease) = self.lease().cloned() else {
                    return Ok(());
                };
                if let Ok(prepared) = result {
                    let _ = self.queue.store_prepared_local_checkpoint(&lease, &prepared)?;
                }
                Ok(())
            }
            CkptResult::StagedVerified { generation, meta, compressed, result } => {
                let (info, ckpt_ref) = *meta;
                if generation != self.generation {
                    return Ok(());
                }
                self.verifying_checkpoints.remove(&info.canvas);
                let lease = self.lease()?.clone();
                match result {
                    Ok(boxed) => {
                        let (ckpt, state) = *boxed;
                        let Some(replica) = self.replicas.get_mut(&info.canvas) else {
                            return Ok(());
                        };
                        self.queue.commit_verified_checkpoint(&lease, &info, &ckpt_ref, &compressed, &ckpt)?;
                        replica.install_prevalidated_checkpoint(state)?;
                        if let Some(bf) = self.history_backfills.remove(&info.canvas) {
                            self.outbound.push_back(Event::Error {
                                sequence: bf.sequence,
                                message: "Canvas checkpoint updated while loading history; retry review to finish loading.".into(),
                            });
                        }
                        if !replica.complete() {
                            self.requests.push_front((
                                0,
                                Action::Events {
                                    canvas: info.canvas,
                                    after: replica.accepted().revision,
                                    through: Some(replica.info().revision),
                                    limit: wire::MAX_PAGE,
                                },
                            ));
                        } else {
                            self.ready(info.canvas)?;
                        }
                        Ok(())
                    }
                    Err(error) => {
                        let _ = self.queue.clear_checkpoint_stage(&lease, info.canvas);
                        Err(error)
                    }
                }
            }
        }
    }

    fn queue_info_if_absent(&mut self, canvas: CanvasId) {
        if !self.requests.iter().any(|(_, action)| matches!(action, Action::Info { canvas: c } if *c == canvas)) {
            self.requests.push_front((0, Action::Info { canvas }));
        }
        self.network_after = Instant::now();
    }

    fn is_ws_canvas_subscribed(&self, canvas: CanvasId) -> bool {
        let Some(WsSlot::Active(ws)) = &self.ws else { return false };
        let Some(replica) = self.replicas.get(&canvas) else { return false };
        ws.is_canvas_subscribed(canvas, replica.info().epoch)
    }

    fn sync_ws(&mut self, trusted_certificate: Option<&[u8]>, wakeup: &Arc<Wakeup>) {
        if !self.auth_fence.allowed(self.auth_ticket) {
            self.ws = None;
            return;
        }
        let Some(access) = &self.access else {
            self.ws = None;
            return;
        };
        let desired = self.selected.and_then(|canvas| self.replicas.get(&canvas).map(|r| (canvas, r.info().epoch)));
        if let Some(WsSlot::KickedCanvas { canvas: kc, epoch: ke }) = self.ws {
            if desired == Some((kc, ke)) {
                return;
            }
            self.ws = None;
        }
        if self.ws.is_none() && !self.ws_stopped && desired.is_some() {
            let wakeup_cb = Arc::clone(wakeup);
            let cfg = crate::world_ws::WsConnectConfig {
                endpoint: access.scope.endpoint.clone(),
                credential: access.credential.clone(),
                trusted_certificate_pem: trusted_certificate.map(|pem| pem.to_vec()),
                auth: crate::world_ws::WsAuth { fence: Arc::clone(&self.auth_fence), ticket: self.auth_ticket, parent: access.auth.clone() },
                on_wake: Arc::new(move || wakeup_cb.notify()),
                keepalive_interval: crate::world_ws::KEEPALIVE_INTERVAL,
                read_idle_timeout: crate::world_ws::READ_IDLE_TIMEOUT,
            };
            match crate::world_ws::WsClient::start(cfg) {
                Ok(client) => self.ws = Some(WsSlot::Active(client)),
                Err(_) => self.ws_stopped = true,
            }
        }
        if let Some(WsSlot::Active(ws)) = &self.ws {
            ws.set_canvas(desired);
        }
    }

    fn poll_ws(&mut self) -> bool {
        let mut events = Vec::new();
        if let Some(WsSlot::Active(ws)) = &self.ws {
            while let Some(ev) = ws.poll() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return false;
        }
        for ev in events {
            match ev {
                crate::world_ws::WsEvent::Connected | crate::world_ws::WsEvent::SubscribedRoom { .. } | crate::world_ws::WsEvent::RoomRevision { .. } => {}
                crate::world_ws::WsEvent::Disconnected => {
                    self.ws_presence_disconnected();
                    self.next_poll = Instant::now();
                }
                crate::world_ws::WsEvent::SubscribedCanvas { canvas, epoch, revision } => {
                    if self.selected == Some(canvas) {
                        self.next_poll = Instant::now() + HTTP_POLL_WS_SAFETY_NET;
                        if self.replicas.get(&canvas).is_some_and(|r| r.info().epoch != epoch || r.info().revision < revision) {
                            self.queue_info_if_absent(canvas);
                        }
                    }
                }
                crate::world_ws::WsEvent::CanvasRevision { canvas, revision, epoch } => {
                    if self.selected == Some(canvas) && self.replicas.get(&canvas).is_some_and(|r| r.info().epoch != epoch || r.info().revision < revision) {
                        self.queue_info_if_absent(canvas);
                    }
                }
                crate::world_ws::WsEvent::CanvasMembersChanged { canvas } => {
                    if self.selected == Some(canvas) && !self.outbound.iter().any(|ev| matches!(ev, Event::CanvasMembersChanged { canvas: c } if *c == canvas))
                    {
                        self.outbound.push_back(Event::CanvasMembersChanged { canvas });
                    }
                }
                crate::world_ws::WsEvent::CanvasPresence { canvas, peers } => {
                    self.ws_presence_received(canvas, peers);
                }
                crate::world_ws::WsEvent::Kicked { canvas, room, .. } => {
                    if let Some(kicked_canvas) = canvas {
                        let kicked_epoch = self.replicas.get(&kicked_canvas).map_or(0, |r| r.info().epoch);
                        self.ws = Some(WsSlot::KickedCanvas { canvas: kicked_canvas, epoch: kicked_epoch });
                    } else if room.is_some() {
                        self.ws = None;
                    } else {
                        self.ws = None;
                        self.ws_stopped = true;
                    }
                    self.ws_presence_disconnected();
                    let _ = self.invalidate_presence();
                    if let Some(c) = canvas.or(self.selected)
                        && self.selected == Some(c)
                    {
                        self.queue_info_if_absent(c);
                    }
                    self.next_poll = Instant::now();
                }
                crate::world_ws::WsEvent::Fatal { status, message } => {
                    self.ws = None;
                    self.ws_stopped = true;
                    self.ws_presence_disconnected();
                    if status == Some(426) {
                        self.outbound.push_back(Event::Error { sequence: 0, message });
                    } else if let Some(c) = self.selected {
                        self.queue_info_if_absent(c);
                    }
                    self.next_poll = Instant::now();
                }
            }
        }
        true
    }

    fn is_background_request(selected: Option<CanvasId>, action: &Action) -> bool {
        match action {
            Action::List { .. } | Action::Trash { .. } | Action::People { .. } | Action::GetPrefs { .. } | Action::FetchMedia { .. } => true,
            Action::Info { canvas } | Action::Events { canvas, .. } | Action::CheckpointMeta { canvas } | Action::CheckpointChunk { canvas, .. } => {
                selected != Some(*canvas)
            }
            _ => false,
        }
    }

    fn pop_first_request(&mut self, mut pred: impl FnMut(&Action) -> bool) -> Option<(u64, Action)> {
        let idx = self.requests.iter().position(|(_, action)| pred(action))?;
        self.requests.remove(idx)
    }

    fn has_canvas_sync_request(&self, canvas: CanvasId) -> bool {
        self.requests.iter().any(|(_, action)| {
            matches!(
                action,
                Action::Info { canvas: c }
                    | Action::Events { canvas: c, .. }
                    | Action::CheckpointMeta { canvas: c }
                    | Action::CheckpointChunk { canvas: c, .. }
                    if *c == canvas
            )
        })
    }

    fn upload_work_for_ops(&mut self, lease: &Activation, ops: &[WorldOp]) -> Result<Option<(u64, Action)>> {
        let Some(first) = ops.first() else {
            return Ok(None);
        };
        if let Some((hash, bytes)) = self.queue.next_pending_patch_blob(lease, first.canvas, first)? {
            let reuse =
                self.patch_lane.active_upload.as_ref().is_some_and(|u| u.canvas == first.canvas && u.hash == hash && u.next_offset < u.bytes.len() as u64);
            if !reuse {
                self.patch_lane.active_upload = Some(patch::PatchUploadState { canvas: first.canvas, hash, bytes, next_offset: 0 });
            }
            return Ok(self.patch_lane.active_upload.as_ref().and_then(patch::PatchUploadState::next_chunk_action).map(|action| (0, action)));
        }
        self.patch_lane.active_upload = None;
        if matches!(first.action, Edit::PlaceMedia { .. } | Edit::CopyStroke { .. }) || self.single_op_remaining.get(&first.canvas).copied().unwrap_or(0) > 0 {
            return Ok(Some((0, upload_action(first.clone())?)));
        }
        // Envelope overhead for `{"version":8,"action":{"kind":"append_batch","operations":[...]}}`.
        let mut batch_bytes = 96usize;
        let first_bytes = serde_json::to_vec(first).map_err(other)?.len();
        batch_bytes = batch_bytes.saturating_add(first_bytes);
        let mut batch = Vec::with_capacity(ops.len().min(wire::MAX_APPEND_BATCH));
        batch.push(first.clone());
        let mut expected_seq = first.sequence.checked_add(1);
        for op in ops.iter().skip(1) {
            if batch.len() >= wire::MAX_APPEND_BATCH {
                break;
            }
            if matches!(op.action, Edit::PlaceMedia { .. } | Edit::CopyStroke { .. }) {
                break;
            }
            if op.canvas != first.canvas
                || op.author != first.author
                || op.device != first.device
                || op.authority_epoch != first.authority_epoch
                || Some(op.sequence) != expected_seq
                || batch.iter().any(|prev| prev.id == op.id)
            {
                break;
            }
            if matches!(op.action, Edit::AddPatch { .. }) && self.queue.next_pending_patch_blob(lease, op.canvas, op)?.is_some() {
                break;
            }
            let op_bytes = serde_json::to_vec(op).map_err(other)?.len();
            if batch_bytes.saturating_add(op_bytes).saturating_add(1) > MAX_APPEND_BATCH_BYTES {
                break;
            }
            batch_bytes = batch_bytes.saturating_add(op_bytes).saturating_add(1);
            expected_seq = op.sequence.checked_add(1);
            batch.push(op.clone());
        }
        if batch.len() <= 1 {
            let op = batch.into_iter().next().ok_or_else(|| other("Empty upload batch"))?;
            Ok(Some((0, upload_action(op)?)))
        } else {
            Ok(Some((0, Action::AppendBatch { operations: batch })))
        }
    }

    fn next_pending_upload_work(&mut self, lease: &Activation) -> Result<PendingUploadPlan> {
        if let Some(selected) = self.selected {
            self.ensure_pending_cached(lease, selected)?;
            if let Some(ops) = self.pending_cache.get(&selected).filter(|ops| !ops.is_empty()).cloned() {
                if self.replicas.get(&selected).is_some_and(WorldReplica::complete) {
                    return Ok(PendingUploadPlan { ready: self.upload_work_for_ops(lease, &ops)?, fallback_incomplete: None });
                }
                return Ok(PendingUploadPlan { ready: Some((0, Action::Info { canvas: selected })), fallback_incomplete: None });
            }
        }
        let mut cursor = None;
        let mut seen_canvases = std::collections::BTreeSet::new();
        let mut fallback_incomplete = None;
        for _ in 0..16 {
            let page = self.queue.pending_page(lease, cursor, 64)?;
            for queued in &page.items {
                let canvas = queued.operation.canvas;
                if !seen_canvases.insert(canvas) {
                    continue;
                }
                if self.replicas.get(&canvas).is_some_and(WorldReplica::complete) {
                    self.ensure_pending_cached(lease, canvas)?;
                    let ops = self.pending_cache.get(&canvas).filter(|ops| !ops.is_empty()).cloned().unwrap_or_else(|| vec![queued.operation.clone()]);
                    return Ok(PendingUploadPlan { ready: self.upload_work_for_ops(lease, &ops)?, fallback_incomplete: None });
                }
                if fallback_incomplete.is_none() {
                    fallback_incomplete = Some(canvas);
                }
            }
            let Some(next) = page.next else { break };
            cursor = Some(next);
        }
        Ok(PendingUploadPlan { ready: None, fallback_incomplete })
    }

    fn schedule(&mut self, sender: &SyncSender<Job>) -> Result<()> {
        if !self.auth_fence.allowed(self.auth_ticket) {
            return Ok(());
        }
        let now = Instant::now();
        let ws_healthy = self.selected.is_some_and(|canvas| self.is_ws_canvas_subscribed(canvas));
        let poll_interval = if ws_healthy { HTTP_POLL_WS_SAFETY_NET } else { HTTP_POLL_FALLBACK };
        if !ws_healthy && self.next_poll > now + HTTP_POLL_FALLBACK {
            self.next_poll = now;
        }
        if self.inflight || self.access.is_none() || now < self.network_after {
            return Ok(());
        }
        let lease = self.lease()?.clone();
        self.queue.ensure_current(&lease)?;
        let selected = self.selected;
        let work = if let Some(work) = self.pop_first_request(|action| !Self::is_background_request(selected, action)) {
            Some(work)
        } else {
            let PendingUploadPlan { ready: ready_upload, fallback_incomplete } = self.next_pending_upload_work(&lease)?;
            if let Some(work) = ready_upload {
                Some(work)
            } else if let Some(dl) = self.patch_lane.active_download.as_ref().filter(|dl| !dl.sequences.is_empty() || selected == Some(dl.canvas)) {
                Some((dl.sequences.first().copied().unwrap_or(0), Action::FetchMedia { canvas: dl.canvas, hash: dl.hash, offset: dl.bytes.len() as u64 }))
            } else if let Some(work) = self.next_patch_download_work(&lease, true)? {
                Some(work)
            } else if let Some(work) = self.requests.pop_front() {
                Some(work)
            } else if let Some(canvas) = fallback_incomplete {
                if !self.has_canvas_sync_request(canvas) { Some((0, Action::Info { canvas })) } else { None }
            } else if let Some(dl) = &self.patch_lane.active_download {
                Some((dl.sequences.first().copied().unwrap_or(0), Action::FetchMedia { canvas: dl.canvas, hash: dl.hash, offset: dl.bytes.len() as u64 }))
            } else if let Some(work) = self.next_patch_download_work(&lease, false)? {
                Some(work)
            } else if now >= self.next_poll {
                self.next_poll = now + poll_interval;
                self.selected.map(|canvas| (0, Action::Info { canvas }))
            } else {
                None
            }
        };
        let Some((sequence, action)) = work else { return Ok(()) };
        let Some(access) = &self.access else { return Ok(()) };
        sender
            .try_send(Job {
                ticket: self.auth_ticket,
                auth: access.auth.clone(),
                generation: self.generation,
                sequence,
                endpoint: access.scope.endpoint.clone(),
                credential: access.credential.clone(),
                action,
            })
            .map_err(|_| Error::Busy)?;
        self.inflight = true;
        Ok(())
    }

    fn next_patch_download_work(&mut self, lease: &Activation, only_active: bool) -> Result<Option<(u64, Action)>> {
        loop {
            let idx = if only_active {
                let selected = self.selected;
                self.patch_lane.download_queue.iter().position(|(seq, canvas, _)| *seq != 0 || selected == Some(*canvas))
            } else if self.patch_lane.download_queue.is_empty() {
                None
            } else {
                Some(0)
            };
            let Some(idx) = idx else { break };
            let Some((seq, canvas, hash)) = self.patch_lane.download_queue.remove(idx) else { break };
            let cached = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(canvas, hash);
            if let Some(bytes) = cached {
                if seq != 0 {
                    self.outbound.push_back(Event::PatchBlob { sequence: seq, canvas, hash, bytes });
                }
                continue;
            }
            if let Some(bytes) = self.queue.load_patch_blob(lease, canvas, hash)? {
                let bytes = Arc::new(bytes);
                self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(canvas, hash, Arc::clone(&bytes));
                if seq != 0 {
                    self.outbound.push_back(Event::PatchBlob { sequence: seq, canvas, hash, bytes });
                }
                continue;
            }
            if only_active && let Some(prev) = self.patch_lane.active_download.take() {
                self.patch_lane.download_queue.push_back((0, prev.canvas, prev.hash));
            }
            let mut dl = patch::PatchDownloadState { canvas, hash, sequences: Vec::new(), bytes: Vec::new(), expected_total: None };
            dl.add_sequence(seq);
            self.patch_lane.active_download = Some(dl);
            return Ok(Some((seq, Action::FetchMedia { canvas, hash, offset: 0 })));
        }
        Ok(None)
    }
}

fn take_presence(slot: &Mutex<Option<PresenceEnvelope>>) -> Option<PresenceEnvelope> {
    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
}

#[allow(clippy::too_many_arguments)]
fn run(
    database: PathBuf,
    trusted_certificate: Option<Vec<u8>>,
    commands: Receiver<Envelope>,
    events: &SyncSender<Stamped<Event>>,
    auth_fence: Arc<AuthFence>,
    priority: Arc<Priority<Envelope>>,
    presence_slot: Arc<Mutex<Option<PresenceEnvelope>>>,
    wakeup: Arc<Wakeup>,
    ui_wakeup: crate::WakeupNotifier,
    patch_cache: Arc<Mutex<patch::PatchBlobCache>>,
) -> Result<()> {
    let queue = WorldOutbox::open(database)?;
    let transport = Transport::new(trusted_certificate.as_deref())?;
    let presence_pool = presence::Pool::start(trusted_certificate.as_deref(), Arc::clone(&auth_fence))?;
    let (sender, network) = mpsc::sync_channel::<Job>(1);
    let (replies, receive) = mpsc::sync_channel(1);
    let ckpt_queue = Arc::new((Mutex::new(ClientCkptQueueState::default()), Condvar::new()));
    let (ckpt_done_tx, ckpt_done_rx) = mpsc::sync_channel::<CkptResult>(MAX_CLIENT_CKPT_BACKLOG);
    let ckpt_thread = spawn_client_ckpt_worker(Arc::clone(&ckpt_queue), ckpt_done_tx).map_err(|e| Error::Storage(e.to_string()))?;
    let network_fence = Arc::clone(&auth_fence);
    let network_thread = std::thread::Builder::new()
        .name("komaphone-world-http".into())
        .spawn(move || {
            while let Ok(job) = network.recv() {
                let result = job.call(&transport, &network_fence);
                if replies.send(Reply { generation: job.generation, sequence: job.sequence, action: job.action, result }).is_err() {
                    break;
                }
            }
        })
        .map_err(|e| Error::Storage(e.to_string()))?;
    let now = Instant::now();
    let mut state = Coordinator {
        auth_ticket: auth_fence.ticket(),
        auth_fence: Arc::clone(&auth_fence),
        queue,
        access: None,
        lease: None,
        generation: 0,
        replicas: BTreeMap::new(),
        pending_cache: HashMap::new(),
        single_op_remaining: HashMap::new(),
        checkpoint_transfers: BTreeMap::new(),
        verifying_checkpoints: BTreeMap::new(),
        history_backfills: BTreeMap::new(),
        ckpt_jobs_out: VecDeque::new(),
        selected: None,
        requests: VecDeque::new(),
        recovery_resume: BTreeMap::new(),
        outbound: VecDeque::new(),
        inflight: false,
        next_poll: now,
        network_after: now,
        retry_failures: 0,
        retry_jitter_seq: 0,
        cached_directory: None,
        directory_start: None,
        directory_scan: None,
        presence: presence::Lane::default(),
        ws: None,
        ws_stopped: false,
        patch_cache,
        patch_lane: patch::PatchTransferLane::default(),
        ui_wakeup,
    };
    loop {
        if !auth_fence.current(state.auth_ticket) {
            state.auth_ticket = auth_fence.ticket();
            if let Err(error) = state.access(0, None) {
                state.access = None;
                state.lease = None;
                state.requests.clear();
                state.patch_lane.clear();
                state.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).reset(None);
                state.outbound.retain(|event| matches!(event, Event::Saved { .. } | Event::ViewSaved { .. }));
                state.outbound.push_back(Event::Error { sequence: 0, message: error.to_string() });
            }
        }
        wakeup.clear();
        let immediate = priority.take();
        let wait = if state.inflight
            || !state.requests.is_empty()
            || !state.verifying_checkpoints.is_empty()
            || state.patch_lane.has_active_work()
            || state.presence_active()
        {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(10)
        };
        let mut did_work = false;
        let handle_envelope = |envelope: Envelope, state: &mut Coordinator| {
            if !auth_fence.current(envelope.ticket) {
                return;
            }
            if state.auth_ticket >> 1 != envelope.ticket >> 1 {
                let _ = state.access(0, None);
            }
            state.auth_ticket = envelope.ticket;
            let result = match envelope.command {
                Command::Relocate { relocation, access } => (|| {
                    state.access(envelope.sequence, None)?;
                    let identity = access.verify_identity(trusted_certificate.as_deref())?;
                    if !auth_fence.current(envelope.ticket) {
                        return Err(other("Service move canceled by account change"));
                    }
                    state.queue.relocate_endpoint(&relocation, &identity)?;
                    state.outbound.push_back(Event::Relocated { sequence: envelope.sequence, id: relocation.id });
                    Ok(())
                })(),
                Command::Access(access) => {
                    let active = access.is_some();
                    let result = state.access(envelope.sequence, access);
                    if result.is_ok() && active && !auth_fence.resume(envelope.ticket) {
                        let _ = state.access(envelope.sequence, None);
                    }
                    result
                }
                command => {
                    if auth_fence.allowed(envelope.ticket) {
                        state.command_with_events(envelope.sequence, command, Some(events))
                    } else {
                        Err(other("Canvas account is paused; reconnect before sharing"))
                    }
                }
            };
            if let Err(error) = result {
                state.outbound.push_back(Event::Error { sequence: envelope.sequence, message: error.to_string() });
            }
        };
        if let Some(envelope) = immediate {
            did_work = true;
            handle_envelope(envelope, &mut state);
        } else if state.outbound.len() < 32 {
            if let Some(presence_env) = take_presence(&presence_slot) {
                did_work = true;
                if auth_fence.current(presence_env.ticket)
                    && auth_fence.allowed(presence_env.ticket)
                    && state.auth_ticket >> 1 == presence_env.ticket >> 1
                    && state.lease().is_ok()
                {
                    state.auth_ticket = presence_env.ticket;
                    state.presence_enqueue(presence_env.sequence, presence_env.action);
                }
            }
            match commands.try_recv() {
                Ok(envelope) => {
                    did_work = true;
                    handle_envelope(envelope, &mut state);
                }
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Ok(reply) = receive.try_recv() {
            did_work = true;
            let sequence = reply.sequence;
            if !auth_fence.allowed(state.auth_ticket) {
                state.inflight = false;
            } else if let Err(error) = state.reply(reply) {
                state.outbound.push_back(Event::Error { sequence, message: error.to_string() });
            }
        }
        // Dispatch queued off-thread checkpoint compression / staged verification jobs without blocking.
        if !state.ckpt_jobs_out.is_empty() {
            let mut guard = ckpt_queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while let Some(job) = state.ckpt_jobs_out.pop_front() {
                guard.push(job);
            }
            ckpt_queue.1.notify_one();
        }
        // Poll completed off-thread checkpoint jobs (at most 1 per loop turn so local edits stay immediate).
        if let Ok(done) = ckpt_done_rx.try_recv() {
            did_work = true;
            if auth_fence.allowed(state.auth_ticket)
                && let Err(error) = state.handle_checkpoint_result(done)
            {
                state.outbound.push_back(Event::Error { sequence: 0, message: error.to_string() });
            }
        }
        state.sync_ws(trusted_certificate.as_deref(), &wakeup);
        if state.outbound.len() < 32 && state.poll_ws() {
            did_work = true;
        }
        for _ in 0..presence::SLOTS {
            if state.outbound.len() >= 32 {
                break;
            }
            let Some((slot, reply)) = presence_pool.poll() else { break };
            did_work = true;
            state.presence_reply(slot, reply, Instant::now());
        }
        if state.outbound.len() < 32
            && let Err(error) = state.schedule_presence(presence_pool.senders(), Instant::now())
        {
            state.outbound.push_back(Event::Error { sequence: 0, message: error.to_string() });
        }
        if state.outbound.len() < 32
            && let Err(error) = state.cached_directory_page()
        {
            state.outbound.push_back(Event::Error { sequence: 0, message: error.to_string() });
        }
        if state.outbound.len() < 32
            && let Err(error) = state.schedule(&sender)
        {
            state.outbound.push_back(Event::Error { sequence: 0, message: error.to_string() });
            let delay = state.next_transient_backoff(0);
            state.network_after = Instant::now() + delay;
        }
        if !state.flush_outbound(events) {
            return Ok(());
        }
        if !did_work {
            wakeup.wait_timeout(if state.outbound.len() >= 32 { Duration::from_millis(10) } else { wait });
        }
    }
    state.ws = None;
    drop(sender);
    drop(receive);
    drop(ckpt_done_rx);
    {
        let mut guard = ckpt_queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.closed = true;
        ckpt_queue.1.notify_all();
    }
    drop(presence_pool);
    let _ = ckpt_thread.join();
    network_thread.join().map_err(|_| Error::Unavailable)?;
    Ok(())
}

#[cfg(test)]
mod tests;
