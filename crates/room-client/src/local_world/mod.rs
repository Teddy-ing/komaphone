//! Unlimited per-canvas local storage backed by a dedicated background `LocalWorldWorker`
//! with zero network transport and no canvas-count or SQLite size quota.
use crate::{
    Error, Result, WakeupCallback, WakeupNotifier,
    world_queue::ViewerState,
    world_worker::patch::{LayerLockViolation, PatchBlobCache, target_layer_lock_violation_with_pending},
};
use photocraft_scene::{
    CanvasId, OwnerId, sha256_hex,
    shared::{
        AcceptedOp, DeviceId, Edit, MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, OpId, PatchAssetRole, RasterPatch, WorldCheckpoint, WorldOp, WorldState,
        chain_hash_step, media::AssetHash,
    },
    world_protocol as wire,
};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread::JoinHandle,
    time::Duration,
};

mod canvas_io;
mod copy;
mod fs_util;
mod identity;
mod index;

pub use canvas_io::{LOCAL_CHECKPOINT_STRIDE, load_canvas_state, load_canvas_state_full};
pub use copy::prepare_copy_world;
pub use fs_util::{blob_path, canvas_dir, read_blob, thumb_path, write_file_atomic};

const COMMAND_CHANNEL_CAP: usize = 128;
const EVENT_CHANNEL_CAP: usize = 128;
const MAX_CKPT_QUEUE: usize = 4;

pub enum LocalCommand {
    List,
    Trash,
    Create { canvas: CanvasId, name: String },
    Open(CanvasId),
    LoadFullHistory(CanvasId),
    Edit { canvas: CanvasId, action: Edit },
    EditWithId { canvas: CanvasId, id: OpId, action: Edit },
    AddPatch { canvas: CanvasId, patch: Box<RasterPatch>, blobs: Vec<(AssetHash, Vec<u8>)> },
    AddPatchWithId { canvas: CanvasId, id: OpId, patch: Box<RasterPatch>, blobs: Vec<(AssetHash, Vec<u8>)> },
    ReadPatchBlob { canvas: CanvasId, hash: AssetHash },
    FetchMedia { canvas: CanvasId, hash: AssetHash, offset: u64 },
    SaveView { canvas: CanvasId, state: ViewerState },
    Delete { canvas: CanvasId, expected_epoch: u64 },
    RestoreOriginal { canvas: CanvasId, expected_epoch: u64 },
    PurgeTrashed { canvas: CanvasId },
    ImportCanvas { world: Box<WorldState>, view: Option<ViewerState>, blobs: Vec<(AssetHash, Vec<u8>)>, thumb: Option<Vec<u8>> },
    Compact(CanvasId),
}

pub enum LocalEvent {
    Stopped { message: String },
    Canvases { sequence: u64, items: Vec<wire::CanvasSummary> },
    Trash { sequence: u64, items: Vec<wire::TrashedCanvas> },
    Canvas { sequence: u64, info: wire::CanvasSummary },
    Deleted { sequence: u64, canvas: CanvasId },
    Purged { sequence: u64, canvas: CanvasId },
    State { info: wire::CanvasSummary, canonical: Arc<WorldState>, display: Arc<WorldState>, view: Option<ViewerState> },
    Saved { sequence: u64, operation: WorldOp },
    ViewSaved { sequence: u64, canvas: CanvasId },
    PatchBlob { sequence: u64, canvas: CanvasId, hash: AssetHash, bytes: Arc<Vec<u8>> },
    MediaChunk { sequence: u64, bytes: Vec<u8>, total: u64 },
    Error { sequence: u64, message: String },
}

struct Envelope {
    sequence: u64,
    command: LocalCommand,
}

pub struct LocalWorldWorker {
    root: PathBuf,
    identity: (OwnerId, DeviceId),
    alive: Arc<AtomicBool>,
    tx: Option<SyncSender<Envelope>>,
    rx: Receiver<LocalEvent>,
    sequence: AtomicU64,
    join: Option<JoinHandle<()>>,
    ui_wakeup: WakeupNotifier,
    patch_cache: Arc<Mutex<PatchBlobCache>>,
}

impl LocalWorldWorker {
    /// Synchronously canonicalize `root`, initialize/load `identity.json` and `index.sqlite3`,
    /// and launch the dedicated background local-canvas worker thread.
    pub fn start(root: PathBuf) -> Result<Self> {
        let canonical_root = fs_util::ensure_canonical_dir(&root)?;
        let identity = identity::load_or_create_identity(&canonical_root)?;
        let index = index::LocalIndex::open(&fs_util::index_db_path(&canonical_root))?;

        let (tx, commands) = mpsc::sync_channel::<Envelope>(COMMAND_CHANNEL_CAP);
        let (events, rx) = mpsc::sync_channel::<LocalEvent>(EVENT_CHANNEL_CAP);
        let ui_wakeup = WakeupNotifier::default();
        let patch_cache = Arc::new(Mutex::new(PatchBlobCache::default()));
        let alive = Arc::new(AtomicBool::new(true));

        let worker_root = canonical_root.clone();
        let worker_ui_wakeup = ui_wakeup.clone();
        let exit_ui_wakeup = ui_wakeup.clone();
        let worker_patch_cache = Arc::clone(&patch_cache);
        let running = Arc::clone(&alive);

        let join = std::thread::Builder::new()
            .name("komaphone-local-world".into())
            .spawn(move || {
                if let Err(error) = run_worker(worker_root, identity, index, commands, &events, worker_ui_wakeup, worker_patch_cache) {
                    running.store(false, Ordering::Release);
                    let _ = events.try_send(LocalEvent::Stopped { message: error.to_string() });
                }
                running.store(false, Ordering::Release);
                exit_ui_wakeup.wake();
            })
            .map_err(|e| Error::Storage(e.to_string()))?;

        Ok(Self { root: canonical_root, identity, alive, tx: Some(tx), rx, sequence: AtomicU64::new(1), join: Some(join), ui_wakeup, patch_cache })
    }

    pub fn identity(&self) -> (OwnerId, DeviceId) {
        self.identity
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn set_wakeup(&self, wakeup: WakeupCallback) {
        self.ui_wakeup.set(Some(wakeup));
        if !self.alive.load(Ordering::Acquire) {
            self.ui_wakeup.wake();
        }
    }

    pub fn send(&self, command: LocalCommand) -> Result<u64> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(Error::Unavailable);
        }
        let Some(tx) = &self.tx else {
            return Err(Error::Unavailable);
        };
        let sequence = self.sequence.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)).map_err(|_| Error::Busy)?;
        tx.try_send(Envelope { sequence, command }).map_err(|err| match err {
            mpsc::TrySendError::Full(_) => Error::Busy,
            mpsc::TrySendError::Disconnected(_) => Error::Unavailable,
        })?;
        Ok(sequence)
    }

    pub fn poll(&self) -> std::result::Result<LocalEvent, TryRecvError> {
        self.rx.try_recv()
    }

    pub fn cached_patch_blob(&self, canvas: CanvasId, hash: AssetHash) -> Option<Arc<Vec<u8>>> {
        self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(canvas, hash)
    }

    pub fn load_full_history(&self, canvas: CanvasId) -> Result<u64> {
        self.send(LocalCommand::LoadFullHistory(canvas))
    }

    pub fn edit_with_id(&self, canvas: CanvasId, id: OpId, action: Edit) -> Result<u64> {
        self.send(LocalCommand::EditWithId { canvas, id, action })
    }

    pub fn add_patch(&self, canvas: CanvasId, patch: RasterPatch, blobs: Vec<(AssetHash, Vec<u8>)>) -> Result<u64> {
        self.send(LocalCommand::AddPatch { canvas, patch: Box::new(patch), blobs })
    }

    pub fn add_patch_with_id(&self, canvas: CanvasId, id: OpId, patch: RasterPatch, blobs: Vec<(AssetHash, Vec<u8>)>) -> Result<u64> {
        self.send(LocalCommand::AddPatchWithId { canvas, id, patch: Box::new(patch), blobs })
    }

    pub fn read_patch_blob(&self, canvas: CanvasId, hash: AssetHash) -> Result<u64> {
        self.send(LocalCommand::ReadPatchBlob { canvas, hash })
    }

    pub fn save_view(&self, canvas: CanvasId, state: ViewerState) -> Result<u64> {
        self.send(LocalCommand::SaveView { canvas, state })
    }

    pub fn compact(&self, canvas: CanvasId) -> Result<u64> {
        self.send(LocalCommand::Compact(canvas))
    }
}

impl Drop for LocalWorldWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

enum CkptTask {
    Write { canvas: CanvasId, ckpt: Box<WorldCheckpoint>, chain_hash: String, log_byte_offset: u64 },
    Barrier(SyncSender<()>),
}

#[derive(Default)]
struct CkptQueue {
    writes: BTreeMap<CanvasId, CkptTask>,
    barriers: VecDeque<SyncSender<()>>,
    closed: bool,
}

impl CkptQueue {
    fn push_write(&mut self, canvas: CanvasId, ckpt: WorldCheckpoint, chain_hash: String, log_byte_offset: u64) {
        if !self.writes.contains_key(&canvas)
            && self.writes.len() >= MAX_CKPT_QUEUE
            && let Some(first) = self.writes.keys().next().copied()
        {
            self.writes.remove(&first);
        }
        self.writes.insert(canvas, CkptTask::Write { canvas, ckpt: Box::new(ckpt), chain_hash, log_byte_offset });
    }

    fn cancel_canvas(&mut self, canvas: CanvasId) {
        self.writes.remove(&canvas);
    }

    fn pop(&mut self) -> Option<CkptTask> {
        if let Some(first) = self.writes.keys().next().copied() {
            return self.writes.remove(&first);
        }
        self.barriers.pop_front().map(CkptTask::Barrier)
    }
}

struct BackgroundCheckpointer {
    queue: Arc<(Mutex<CkptQueue>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl BackgroundCheckpointer {
    fn start(root: PathBuf) -> Result<Self> {
        let queue = Arc::new((Mutex::new(CkptQueue::default()), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        let join = std::thread::Builder::new()
            .name("komaphone-local-ckpt".into())
            .spawn(move || {
                loop {
                    let task = {
                        let mut guard = worker_queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        while guard.writes.is_empty() && guard.barriers.is_empty() && !guard.closed {
                            guard = worker_queue.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        if guard.closed && guard.writes.is_empty() && guard.barriers.is_empty() {
                            return;
                        }
                        guard.pop()
                    };
                    match task {
                        Some(CkptTask::Write { canvas, ckpt, chain_hash, log_byte_offset }) => {
                            if canvas_dir(&root, canvas).is_dir() {
                                let _ = canvas_io::write_checkpoint_atomic(&root, canvas, &ckpt, &chain_hash, log_byte_offset);
                            }
                        }
                        Some(CkptTask::Barrier(done)) => {
                            let _ = done.send(());
                        }
                        None => {}
                    }
                }
            })
            .map_err(|e| Error::Storage(e.to_string()))?;
        Ok(Self { queue, join: Some(join) })
    }

    fn enqueue(&self, canvas: CanvasId, ckpt: WorldCheckpoint, chain_hash: String, log_byte_offset: u64) {
        let mut guard = self.queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push_write(canvas, ckpt, chain_hash, log_byte_offset);
        self.queue.1.notify_one();
    }

    fn cancel(&self, canvas: CanvasId) {
        let mut guard = self.queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cancel_canvas(canvas);
    }

    fn flush_barrier(&self) {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut guard = self.queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.barriers.push_back(tx);
            self.queue.1.notify_one();
        }
        let _ = rx.recv();
    }
}

impl Drop for BackgroundCheckpointer {
    fn drop(&mut self) {
        {
            let mut guard = self.queue.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            self.queue.1.notify_all();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct ActiveCanvas {
    info: wire::CanvasSummary,
    world: Arc<WorldState>,
    chain_hash: String,
    last_checkpoint_rev: u64,
    log_byte_offset: u64,
    view: Option<ViewerState>,
}

struct LocalCoordinator {
    root: PathBuf,
    profile: OwnerId,
    device: DeviceId,
    index: index::LocalIndex,
    active: Option<ActiveCanvas>,
    outbound: VecDeque<LocalEvent>,
    patch_cache: Arc<Mutex<PatchBlobCache>>,
    ui_wakeup: WakeupNotifier,
    ckpt: BackgroundCheckpointer,
}

impl LocalCoordinator {
    fn flush_outbound(&mut self, events: &SyncSender<LocalEvent>) -> bool {
        let mut sent_any = false;
        while let Some(event) = self.outbound.pop_front() {
            match events.try_send(event) {
                Ok(()) => sent_any = true,
                Err(mpsc::TrySendError::Full(ev)) => {
                    self.outbound.push_front(ev);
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

    fn publish_active(&mut self) {
        let Some(active) = &self.active else { return };
        let canvas = active.info.canvas;
        self.outbound.retain(|ev| !matches!(ev, LocalEvent::State { info, .. } if info.canvas == canvas));
        self.outbound.push_back(LocalEvent::State {
            info: active.info.clone(),
            canonical: Arc::clone(&active.world),
            display: Arc::clone(&active.world),
            view: active.view.clone(),
        });
    }

    fn warm_patch_blobs(&self, canvas: CanvasId, world: &WorldState) -> Result<()> {
        if world.patches.is_empty() {
            return Ok(());
        }
        for shared in world.patches.values() {
            for (asset_hash, _) in shared.patch.asset_hashes() {
                if self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(canvas, asset_hash) {
                    continue;
                }
                if let Some(bytes) = read_blob(&self.root, canvas, asset_hash)? {
                    self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(canvas, asset_hash, Arc::new(bytes));
                }
            }
        }
        Ok(())
    }

    fn handle_create(&mut self, sequence: u64, canvas: CanvasId, name: String) -> Result<()> {
        photocraft_scene::validate_name(&name).map_err(|e| Error::Invalid(e.to_string()))?;
        if self.index.exists_anywhere(canvas)? {
            return Err(Error::Rejected { code: "conflict".into(), message: "A local canvas with that identity already exists".into() });
        }
        let world = WorldState::new(canvas, self.profile, name.clone()).map_err(|e| Error::Invalid(e.to_string()))?;
        canvas_io::create_empty_canvas_dir(&self.root, &world)?;
        let info = wire::CanvasSummary {
            canvas,
            owner: self.profile,
            name: name.clone(),
            initial_name: name,
            revision: 0,
            epoch: 1,
            import_origin: None,
            updated_ms: fs_util::now_utc_ms(),
        };
        if let Err(err) = self.index.insert_canvas(&info) {
            let _ = fs::remove_dir_all(canvas_dir(&self.root, canvas));
            return Err(err);
        }
        self.outbound.push_back(LocalEvent::Canvas { sequence, info });
        Ok(())
    }

    fn open_internal(&mut self, canvas: CanvasId, prefer_checkpoint: bool) -> Result<()> {
        let mut info = self.index.get_canvas(canvas)?.ok_or_else(|| Error::Invalid("Local canvas not found".into()))?;
        let loaded = canvas_io::load_canvas_with_options(&self.root, canvas, prefer_checkpoint, true)?;
        if loaded.world.owner != info.owner || loaded.world.initial_name() != info.initial_name || loaded.world.import_origin != info.import_origin {
            return Err(Error::Storage("Local canvas files disagree with catalog identity".into()));
        }
        if loaded.world.revision != info.revision || loaded.world.name != info.name {
            let updated_ms = info.updated_ms.max(fs_util::now_utc_ms());
            info = self.index.update_canvas_head(canvas, &loaded.world.name, loaded.world.revision, updated_ms)?;
        }
        let view = canvas_io::load_view_file(&self.root, canvas, self.profile, loaded.world.revision)?;
        self.warm_patch_blobs(canvas, &loaded.world)?;
        self.active = Some(ActiveCanvas {
            info,
            world: Arc::new(loaded.world),
            chain_hash: loaded.chain_hash,
            last_checkpoint_rev: loaded.last_checkpoint_rev,
            log_byte_offset: loaded.log_byte_offset,
            view,
        });
        self.publish_active();
        Ok(())
    }

    fn handle_load_full_history(&mut self, canvas: CanvasId) -> Result<()> {
        if self.active.as_ref().is_some_and(|a| a.info.canvas == canvas && a.world.has_full_history()) {
            self.publish_active();
            return Ok(());
        }
        self.open_internal(canvas, false)
    }

    fn validate_and_stage_patch_blobs(&self, canvas: CanvasId, patch: &RasterPatch, blobs: &[(AssetHash, Vec<u8>)]) -> Result<BTreeMap<AssetHash, Vec<u8>>> {
        patch.validate().map_err(|e| Error::Invalid(e.to_string()))?;
        if patch.canvas != canvas || patch.owner != self.profile {
            return Err(Error::Invalid("Raster patch belongs to another canvas or profile".into()));
        }
        let required = patch.typed_assets();
        let mut provided: BTreeMap<AssetHash, Vec<u8>> = BTreeMap::new();
        for (asset_hash, bytes) in blobs {
            if !required.iter().any(|(req_hash, _, _)| *req_hash == *asset_hash) {
                return Err(Error::Invalid("Unexpected patch asset blob not referenced by raster patch".into()));
            }
            if let Some(existing) = provided.get(asset_hash) {
                if *existing != *bytes {
                    return Err(Error::Invalid("Duplicate patch asset blob disagrees in content".into()));
                }
            } else {
                provided.insert(*asset_hash, bytes.clone());
            }
        }
        let dir = fs_util::ensure_canonical_dir(&canvas_dir(&self.root, canvas))?;
        for (asset_hash, expected_len, role) in &required {
            let max_bytes = match role {
                PatchAssetRole::Rgba8 => MAX_PATCH_RGBA_BYTES,
                PatchAssetRole::Gray8 => MAX_PATCH_MASK_BYTES,
            };
            if *expected_len == 0 || *expected_len > max_bytes {
                return Err(Error::Invalid("Raster patch asset byte length exceeds limit".into()));
            }
            if let Some(bytes) = provided.get(asset_hash) {
                if bytes.len() as u64 != *expected_len || sha256_hex(bytes) != asset_hash.as_str() {
                    return Err(Error::Invalid("Raster patch asset bytes do not match declared hash or length".into()));
                }
                fs_util::write_blob_in_dir(&dir, *asset_hash, bytes, max_bytes)?;
            } else {
                let existing = read_blob(&self.root, canvas, *asset_hash)?.ok_or_else(|| Error::Invalid("Missing PNG bytes for raster patch".into()))?;
                if existing.len() as u64 != *expected_len {
                    return Err(Error::Storage("Saved local patch asset length mismatch".into()));
                }
            }
        }
        Ok(provided)
    }

    fn verify_media_blobs_present(&self, canvas: CanvasId, media: &photocraft_scene::shared::MediaPlacement) -> Result<()> {
        media.validate().map_err(|e| Error::Invalid(e.to_string()))?;
        for frame in &media.frames {
            let existing = read_blob(&self.root, canvas, frame.hash)?.ok_or_else(|| Error::Invalid("Missing local media asset blob".into()))?;
            if existing.len() as u64 != frame.byte_len {
                return Err(Error::Storage("Saved local media asset length mismatch".into()));
            }
        }
        Ok(())
    }

    /// Single canonical preflight & commit helper for both `Edit` and `AddPatch` (`HIC-04`, `HIC-12`).
    fn preflight_and_commit_op(
        &mut self,
        canvas: CanvasId,
        id: Option<OpId>,
        action: Edit,
        patch_blobs: Option<Vec<(AssetHash, Vec<u8>)>>,
        sequence: u64,
        events: &SyncSender<LocalEvent>,
    ) -> Result<()> {
        let Some(active) = &self.active else {
            return Err(Error::Invalid("Open the local canvas before editing".into()));
        };
        if active.info.canvas != canvas {
            return Err(Error::Invalid("Open the matching local canvas before editing".into()));
        }

        // HIC-12: shared layer lock and alpha-lock validation identical to WorldWorker.
        if let Some(violation) = target_layer_lock_violation_with_pending(&active.world, &[], &action) {
            let message = match violation {
                LayerLockViolation::Locked(_) => "That layer is locked; unlock it or choose another layer to continue",
                LayerLockViolation::AlphaLocked(_) => "Transparent pixels are locked on that layer; unlock Alpha Lock or paint with preserve_alpha",
            };
            return Err(Error::Rejected { code: "layer_locked".into(), message: message.into() });
        }

        // Validate & persist blobs BEFORE appending the op so no dangling asset reference can ever hit disk.
        let staged_blobs = match (&action, patch_blobs) {
            (Edit::AddPatch { patch }, Some(blobs)) => Some(self.validate_and_stage_patch_blobs(canvas, patch, &blobs)?),
            (Edit::AddPatch { .. }, None) => {
                return Err(Error::Invalid("Use AddPatch to commit raster patches with their PNG assets".into()));
            }
            (Edit::PlaceMedia { media }, _) => {
                self.verify_media_blobs_present(canvas, media)?;
                None
            }
            _ => None,
        };

        let op_id = match id {
            Some(op_id) => op_id,
            None => OpId::new(&crate::store::random_hex(16)?).map_err(|e| Error::Invalid(e.to_string()))?,
        };
        let (next_seq, next_rev, epoch) = {
            let Some(active) = &self.active else {
                return Err(Error::Invalid("Open the local canvas before editing".into()));
            };
            let next_seq = active.world.next_sequence(self.device).map_err(|e| Error::Invalid(e.to_string()))?;
            let next_rev = active.world.revision.checked_add(1).ok_or_else(|| Error::Invalid("Canvas revision overflow".into()))?;
            (next_seq, next_rev, active.info.epoch)
        };
        let operation = WorldOp { id: op_id, canvas, author: self.profile, device: self.device, sequence: next_seq, authority_epoch: epoch, action };
        operation.validate().map_err(|e| Error::Invalid(e.to_string()))?;
        let accepted = AcceptedOp { revision: next_rev, op: operation.clone() };

        // Apply to in-memory state first (`WorldState::apply` validates completely before mutating any field).
        {
            let Some(active) = &mut self.active else {
                return Err(Error::Invalid("Open the local canvas before editing".into()));
            };
            Arc::make_mut(&mut active.world).apply(&accepted).map_err(|e| Error::Invalid(e.to_string()))?;
        }

        // Persist O(1) to `events.log` + update lightweight `index.sqlite3` head.
        // If disk I/O fails after in-memory apply, evict `active` so durable disk state stays authoritative.
        let (end_offset, ev_hash) = match canvas_io::append_event_frame(&self.root, canvas, &accepted) {
            Ok(pair) => pair,
            Err(err) => {
                self.active = None;
                return Err(err);
            }
        };

        let (updated_info, ckpt_snapshot) = {
            let Some(active) = &mut self.active else {
                return Err(Error::Storage("Local canvas state vanished during commit".into()));
            };
            active.chain_hash = chain_hash_step(&active.chain_hash, accepted.revision, &ev_hash);
            active.log_byte_offset = end_offset;
            let now = fs_util::now_utc_ms();
            let info = match self.index.update_canvas_head(canvas, &active.world.name, active.world.revision, now) {
                Ok(info) => info,
                Err(err) => {
                    self.active = None;
                    return Err(err);
                }
            };
            active.info = info.clone();
            let maybe_ckpt = if active.world.revision.saturating_sub(active.last_checkpoint_rev) >= LOCAL_CHECKPOINT_STRIDE {
                active.last_checkpoint_rev = active.world.revision;
                Some((active.world.to_checkpoint(), active.chain_hash.clone(), active.log_byte_offset))
            } else {
                None
            };
            (info, maybe_ckpt)
        };

        if let Some(blobs) = staged_blobs {
            let mut cache = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for (asset_hash, bytes) in blobs {
                cache.insert(canvas, asset_hash, Arc::new(bytes));
            }
        }

        self.outbound.push_back(LocalEvent::Saved { sequence, operation });
        self.flush_outbound(events);
        self.publish_active();
        self.flush_outbound(events);

        // Off-thread checkpoint compaction outside SQLite tx (`HIC-07`).
        if let Some((ckpt, chain_hash, offset)) = ckpt_snapshot {
            self.ckpt.enqueue(updated_info.canvas, ckpt, chain_hash, offset);
        }
        Ok(())
    }

    fn handle_read_patch_blob(&mut self, sequence: u64, canvas: CanvasId, hash: AssetHash) -> Result<()> {
        if let Some(bytes) = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(canvas, hash) {
            self.outbound.push_back(LocalEvent::PatchBlob { sequence, canvas, hash, bytes });
            return Ok(());
        }
        let Some(bytes) = read_blob(&self.root, canvas, hash)? else {
            return Err(Error::Invalid("Local raster patch asset not found".into()));
        };
        let arc = Arc::new(bytes);
        self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(canvas, hash, Arc::clone(&arc));
        self.outbound.push_back(LocalEvent::PatchBlob { sequence, canvas, hash, bytes: arc });
        Ok(())
    }

    fn handle_fetch_media(&mut self, sequence: u64, canvas: CanvasId, hash: AssetHash, offset: u64) -> Result<()> {
        let bytes = if let Some(cached) = self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(canvas, hash) {
            cached
        } else {
            let Some(raw) = read_blob(&self.root, canvas, hash)? else {
                return Err(Error::Invalid("Local media asset not found".into()));
            };
            let arc = Arc::new(raw);
            self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(canvas, hash, Arc::clone(&arc));
            arc
        };
        let total = bytes.len() as u64;
        if total == 0 || offset >= total {
            return Err(Error::Invalid("Local media offset out of range".into()));
        }
        let start = usize::try_from(offset).map_err(|_| Error::Invalid("Local media offset overflow".into()))?;
        let end = start.saturating_add(wire::MAX_MEDIA_CHUNK_BYTES).min(bytes.len());
        let chunk = bytes.get(start..end).ok_or_else(|| Error::Invalid("Local media slice out of bounds".into()))?.to_vec();
        self.outbound.push_back(LocalEvent::MediaChunk { sequence, bytes: chunk, total });
        Ok(())
    }

    fn handle_save_view(&mut self, sequence: u64, canvas: CanvasId, state: ViewerState) -> Result<()> {
        let Some(info) = self.index.get_canvas(canvas)? else {
            return Err(Error::Invalid("Local canvas not found".into()));
        };
        canvas_io::save_view_file(&self.root, canvas, self.profile, info.revision, &state)?;
        if let Some(active) = &mut self.active
            && active.info.canvas == canvas
        {
            active.view = Some(state);
        }
        self.outbound.push_back(LocalEvent::ViewSaved { sequence, canvas });
        Ok(())
    }

    fn handle_delete(&mut self, sequence: u64, canvas: CanvasId, expected_epoch: u64) -> Result<()> {
        let _ = self.index.move_to_trash(canvas, expected_epoch, fs_util::now_utc_ms())?;
        self.ckpt.cancel(canvas);
        if self.active.as_ref().is_some_and(|a| a.info.canvas == canvas) {
            self.active = None;
        }
        self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_canvas(canvas);
        self.outbound.retain(|ev| !matches!(ev, LocalEvent::State { info, .. } if info.canvas == canvas));
        self.outbound.push_back(LocalEvent::Deleted { sequence, canvas });
        Ok(())
    }

    fn handle_restore(&mut self, sequence: u64, canvas: CanvasId, expected_epoch: u64) -> Result<()> {
        if !fs_util::checkpoint_path(&self.root, canvas).is_file() {
            return Err(Error::Storage("Local canvas files are missing on disk and cannot be restored".into()));
        }
        let info = self.index.restore_from_trash(canvas, expected_epoch, fs_util::now_utc_ms())?;
        self.outbound.push_back(LocalEvent::Canvas { sequence, info });
        Ok(())
    }

    fn handle_purge_trashed(&mut self, sequence: u64, canvas: CanvasId) -> Result<()> {
        self.index.ensure_trashed_not_active(canvas)?;
        self.ckpt.cancel(canvas);
        self.ckpt.flush_barrier();
        let dir = canvas_dir(&self.root, canvas);
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Storage(format!("remove trashed local canvas directory: {e}"))),
        }
        self.index.delete_trashed_row(canvas)?;
        self.patch_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_canvas(canvas);
        self.outbound.push_back(LocalEvent::Purged { sequence, canvas });
        Ok(())
    }

    fn handle_import_canvas(
        &mut self,
        sequence: u64,
        world: WorldState,
        view: Option<ViewerState>,
        blobs: Vec<(AssetHash, Vec<u8>)>,
        thumb: Option<Vec<u8>>,
    ) -> Result<()> {
        if world.owner != self.profile {
            return Err(Error::Invalid("Imported local canvas owner must match local PC identity".into()));
        }
        if self.index.exists_anywhere(world.canvas)? {
            return Err(Error::Rejected { code: "conflict".into(), message: "A local canvas with that identity already exists".into() });
        }
        canvas_io::stage_and_publish_imported_canvas(&self.root, &world, view.as_ref(), &blobs, thumb.as_deref())?;
        let info = wire::CanvasSummary {
            canvas: world.canvas,
            owner: world.owner,
            name: world.name.clone(),
            initial_name: world.initial_name().to_owned(),
            revision: world.revision,
            epoch: 1,
            import_origin: world.import_origin.clone(),
            updated_ms: fs_util::now_utc_ms(),
        };
        if let Err(err) = self.index.insert_canvas(&info) {
            let _ = fs::remove_dir_all(canvas_dir(&self.root, world.canvas));
            return Err(err);
        }
        self.outbound.push_back(LocalEvent::Canvas { sequence, info });
        Ok(())
    }

    fn handle_compact(&mut self, canvas: CanvasId) -> Result<()> {
        let Some(info) = self.index.get_canvas(canvas)? else {
            return Err(Error::Invalid("Local canvas not found".into()));
        };
        let (ckpt, chain, offset) = if let Some(active) = &mut self.active
            && active.info.canvas == canvas
        {
            active.last_checkpoint_rev = active.world.revision;
            (active.world.to_checkpoint(), active.chain_hash.clone(), active.log_byte_offset)
        } else {
            let loaded = canvas_io::load_canvas_with_options(&self.root, canvas, true, true)?;
            (loaded.world.to_checkpoint(), loaded.chain_hash, loaded.log_byte_offset)
        };
        self.ckpt.flush_barrier();
        canvas_io::write_checkpoint_atomic(&self.root, info.canvas, &ckpt, &chain, offset)
    }

    fn dispatch(&mut self, sequence: u64, command: LocalCommand, events: &SyncSender<LocalEvent>) -> Result<()> {
        match command {
            LocalCommand::List => {
                let items = self.index.list_canvases()?;
                self.outbound.push_back(LocalEvent::Canvases { sequence, items });
                Ok(())
            }
            LocalCommand::Trash => {
                let items = self.index.list_trash()?;
                self.outbound.push_back(LocalEvent::Trash { sequence, items });
                Ok(())
            }
            LocalCommand::Create { canvas, name } => self.handle_create(sequence, canvas, name),
            LocalCommand::Open(canvas) => self.open_internal(canvas, true),
            LocalCommand::LoadFullHistory(canvas) => self.handle_load_full_history(canvas),
            LocalCommand::Edit { canvas, action } => self.preflight_and_commit_op(canvas, None, action, None, sequence, events),
            LocalCommand::EditWithId { canvas, id, action } => self.preflight_and_commit_op(canvas, Some(id), action, None, sequence, events),
            LocalCommand::AddPatch { canvas, patch, blobs } => {
                self.preflight_and_commit_op(canvas, None, Edit::AddPatch { patch }, Some(blobs), sequence, events)
            }
            LocalCommand::AddPatchWithId { canvas, id, patch, blobs } => {
                self.preflight_and_commit_op(canvas, Some(id), Edit::AddPatch { patch }, Some(blobs), sequence, events)
            }
            LocalCommand::ReadPatchBlob { canvas, hash } => self.handle_read_patch_blob(sequence, canvas, hash),
            LocalCommand::FetchMedia { canvas, hash, offset } => self.handle_fetch_media(sequence, canvas, hash, offset),
            LocalCommand::SaveView { canvas, state } => self.handle_save_view(sequence, canvas, state),
            LocalCommand::Delete { canvas, expected_epoch } => self.handle_delete(sequence, canvas, expected_epoch),
            LocalCommand::RestoreOriginal { canvas, expected_epoch } => self.handle_restore(sequence, canvas, expected_epoch),
            LocalCommand::PurgeTrashed { canvas } => self.handle_purge_trashed(sequence, canvas),
            LocalCommand::ImportCanvas { world, view, blobs, thumb } => self.handle_import_canvas(sequence, *world, view, blobs, thumb),
            LocalCommand::Compact(canvas) => self.handle_compact(canvas),
        }
    }
}

fn run_worker(
    root: PathBuf,
    identity: (OwnerId, DeviceId),
    index: index::LocalIndex,
    commands: Receiver<Envelope>,
    events: &SyncSender<LocalEvent>,
    ui_wakeup: WakeupNotifier,
    patch_cache: Arc<Mutex<PatchBlobCache>>,
) -> Result<()> {
    let ckpt = BackgroundCheckpointer::start(root.clone())?;
    let mut state =
        LocalCoordinator { root, profile: identity.0, device: identity.1, index, active: None, outbound: VecDeque::new(), patch_cache, ui_wakeup, ckpt };

    loop {
        if !state.flush_outbound(events) {
            return Ok(());
        }
        let next = if state.outbound.is_empty() {
            match commands.recv() {
                Ok(env) => Some(env),
                Err(_) => return Ok(()),
            }
        } else {
            match commands.recv_timeout(Duration::from_millis(5)) {
                Ok(env) => Some(env),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        };
        if let Some(env) = next
            && let Err(error) = state.dispatch(env.sequence, env.command, events)
        {
            state.outbound.push_back(LocalEvent::Error { sequence: env.sequence, message: error.to_string() });
        }
    }
}

#[cfg(test)]
mod tests;
