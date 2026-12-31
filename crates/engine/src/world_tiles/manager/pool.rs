use super::{
    Arc, AtomicBool, AtomicU64, BTreeMap, BTreeSet, BakedCheckpointStore, DecodedMediaStore, DecodedPatchStore, DirtyLog, LAYER_COUNT, LayerTileCheckpointCtx,
    LayerTileComposeParams, LayerTileKey, MAX_QUEUED_DYNAMIC_JOBS, MAX_QUEUED_JOBS, Ordering, SharedStroke, TILE_RGBA_BYTES, VecDeque, WorldRect,
    WorldSceneIndex, compose_world_layer_tile_with_checkpoints, composite_previews_onto_layer_rgba8,
};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

const DISK_MAGIC: &[u8; 8] = b"KLTIL01\0";
const KIND_STATIC_LAYER: u8 = 0;
const KIND_DYNAMIC_LAYER: u8 = 1;
pub(super) const MAX_STATIC_COMPOSE_RETRIES: u8 = 2;
const MAX_PERSISTENT_ERRORS: usize = 256;
pub(super) const DISK_PRUNE_WRITE_CADENCE: u32 = 256;
pub(super) const DISK_PRUNE_TIME_CADENCE: std::time::Duration = std::time::Duration::from_secs(60);

#[inline]
pub(super) fn is_background_priority(priority: JobPriority) -> bool {
    matches!(priority, JobPriority::OverviewPin(_) | JobPriority::Prefetch(_))
}

#[inline]
pub(super) fn max_background_workers_for_threads(threads: usize) -> usize {
    if threads <= 2 { 1 } else { 2 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum JobPriority {
    ColdCoarse(u128),
    AnimatedMedia(u128),
    VisibleActiveLayer(u128),
    VisibleOtherLayer(u128),
    DeferredCoarse(u128),
    OverviewPin(u128),
    Prefetch(u128),
}

pub(super) enum JobKind {
    StaticLayer {
        is_review: bool,
    },
    DynamicLayer {
        elapsed_ms: u64,
        dynamic_sig: u64,
        request_gen: u64,
        previews: Arc<[SharedStroke]>,
        /// When `Some`, layer has no animated media in this tile and already has a valid
        /// static RGBA8 base (`None` = verified empty), allowing fast preview compositing
        /// without replaying committed strokes.
        fast_static_base: Option<Option<Arc<Vec<u8>>>>,
    },
}

pub(super) struct TileJob {
    pub priority: JobPriority,
    pub key: LayerTileKey,
    pub scope_gen: u64,
    pub view_gen: u64,
    pub validated_seq: u64,
    pub scene: Arc<WorldSceneIndex>,
    pub cancel: Arc<AtomicBool>,
    pub kind: JobKind,
}

pub(super) struct CompletedLayerTile {
    pub key: LayerTileKey,
    pub priority: JobPriority,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub near_current: bool,
    pub dynamic_sig: Option<(u64, u64)>,
    pub rgba8: Option<Arc<Vec<u8>>>,
    pub pending_assets: usize,
    pub rendered_objects: usize,
    pub from_disk: bool,
}

pub(super) struct DiskPruneState {
    pub writes_since_prune: u32,
    pub last_prune: Option<std::time::Instant>,
    pub dirty: bool,
    pub prune_runs: u64,
}

#[derive(Clone, Debug)]
struct ComposeFailureEntry {
    validated_seq: u64,
    retries_used: u8,
    exhausted: bool,
}

type ActiveJobKey = (LayerTileKey, u64, u8, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnqueueOutcome {
    Ignored,
    Added,
    PromotedToForeground,
}

struct SharedState {
    pending: Vec<TileJob>,
    /// O(log N) indices mapping each queued `LayerTileKey` to its exact slot in `pending` (`EW24-05`).
    pending_static_idx: BTreeMap<LayerTileKey, usize>,
    pending_dynamic_idx: BTreeMap<LayerTileKey, usize>,
    completed: VecDeque<CompletedLayerTile>,
    active_tiles: BTreeSet<LayerTileKey>,
    active_dynamic_tiles: BTreeSet<LayerTileKey>,
    active_jobs: BTreeSet<ActiveJobKey>,
    inflight_cancels: BTreeMap<ActiveJobKey, Arc<AtomicBool>>,
    inflight_background: usize,
    #[cfg(test)]
    max_observed_inflight_background: usize,
    #[cfg(test)]
    test_background_gate: Arc<(Mutex<bool>, Condvar)>,
    latest_dynamic_gen: BTreeMap<LayerTileKey, u64>,
    latest_static_seq: BTreeMap<LayerTileKey, u64>,
    cpu_validated_seqs: BTreeMap<LayerTileKey, u64>,
    retry_ready_at: BTreeMap<(LayerTileKey, u64), std::time::Instant>,
    compose_failures: BTreeMap<LayerTileKey, ComposeFailureEntry>,
    persistent_compose_errors: BTreeMap<LayerTileKey, (u64, String)>,
    failed_tiles: VecDeque<(LayerTileKey, u64, String)>,
    #[cfg(test)]
    test_compose_fail_counts: BTreeMap<LayerTileKey, usize>,
    #[cfg(test)]
    test_hold_before_publish: Option<(LayerTileKey, u64)>,
    #[cfg(test)]
    test_held_at_publish: BTreeSet<(LayerTileKey, u64)>,
    layer_dirty_logs: [DirtyLog; LAYER_COUNT],
    closed: bool,
}

fn pending_push(guard: &mut SharedState, job: TileJob) {
    let idx = guard.pending.len();
    match job.kind {
        JobKind::StaticLayer { .. } => {
            guard.pending_static_idx.insert(job.key, idx);
        }
        JobKind::DynamicLayer { .. } => {
            guard.pending_dynamic_idx.insert(job.key, idx);
        }
    }
    guard.pending.push(job);
}

fn pending_swap_remove(guard: &mut SharedState, idx: usize) -> Option<TileJob> {
    if idx >= guard.pending.len() {
        return None;
    }
    let removed = guard.pending.swap_remove(idx);
    match removed.kind {
        JobKind::StaticLayer { .. } => {
            guard.pending_static_idx.remove(&removed.key);
        }
        JobKind::DynamicLayer { .. } => {
            guard.pending_dynamic_idx.remove(&removed.key);
        }
    }
    if let Some(swapped) = guard.pending.get(idx) {
        match swapped.kind {
            JobKind::StaticLayer { .. } => {
                guard.pending_static_idx.insert(swapped.key, idx);
            }
            JobKind::DynamicLayer { .. } => {
                guard.pending_dynamic_idx.insert(swapped.key, idx);
            }
        }
    }
    Some(removed)
}

fn rebuild_pending_indices(guard: &mut SharedState) {
    guard.pending_static_idx.clear();
    guard.pending_dynamic_idx.clear();
    for (idx, job) in guard.pending.iter().enumerate() {
        match job.kind {
            JobKind::StaticLayer { .. } => {
                guard.pending_static_idx.insert(job.key, idx);
            }
            JobKind::DynamicLayer { .. } => {
                guard.pending_dynamic_idx.insert(job.key, idx);
            }
        }
    }
}

#[inline]
fn sync_exhausted_flag(guard: &SharedState, flag: &AtomicBool) {
    let any = guard.compose_failures.values().any(|f| f.exhausted);
    flag.store(any, Ordering::Release);
}

#[inline]
fn sync_retry_timers_flag(guard: &SharedState, flag: &AtomicBool) {
    flag.store(!guard.retry_ready_at.is_empty(), Ordering::Release);
}

fn job_key(j: &TileJob) -> ActiveJobKey {
    let (kind_tag, sig_key) = match &j.kind {
        JobKind::StaticLayer { .. } => (KIND_STATIC_LAYER, 0),
        JobKind::DynamicLayer { dynamic_sig, .. } => (KIND_DYNAMIC_LAYER, *dynamic_sig),
    };
    (j.key, j.validated_seq, kind_tag, sig_key)
}

struct ActiveJobGuard {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    key: ActiveJobKey,
    is_background: bool,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        let notify_bg = {
            let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.inflight_cancels.remove(&self.key);
            if self.is_background {
                guard.inflight_background = guard.inflight_background.saturating_sub(1);
            }
            let idx_opt = match self.key.2 {
                KIND_STATIC_LAYER => guard.pending_static_idx.get(&self.key.0).copied(),
                _ => guard.pending_dynamic_idx.get(&self.key.0).copied(),
            };
            let still_pending = idx_opt.and_then(|i| guard.pending.get(i)).is_some_and(|j| job_key(j) == self.key);
            if !still_pending {
                guard.active_jobs.remove(&self.key);
            }
            self.is_background && !guard.pending.is_empty()
        };
        if notify_bg {
            self.state.1.notify_one();
        }
    }
}

struct WorkerCtx {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    scope_gen: Arc<AtomicU64>,
    view_gen: Arc<AtomicU64>,
    media: Arc<Mutex<DecodedMediaStore>>,
    patches: Arc<Mutex<DecodedPatchStore>>,
    checkpoints: Arc<Mutex<BakedCheckpointStore>>,
    disk_dir: Option<PathBuf>,
    disk_max_bytes: u64,
    run_startup_prune: bool,
    max_background_workers: usize,
    prune_state: Arc<Mutex<DiskPruneState>>,
    compose_errors: Arc<AtomicU64>,
    static_baked_by_layer: Arc<[AtomicU64; LAYER_COUNT]>,
    has_exhausted_failures: Arc<AtomicBool>,
    has_retry_timers: Arc<AtomicBool>,
    last_error_warn: Arc<Mutex<Option<std::time::Instant>>>,
    wakeup: photocraft_room_client::WakeupNotifier,
}

pub(super) struct WorkerPoolConfig {
    pub threads: usize,
    pub scope_gen: Arc<AtomicU64>,
    pub view_gen: Arc<AtomicU64>,
    pub media: Arc<Mutex<DecodedMediaStore>>,
    pub patches: Arc<Mutex<DecodedPatchStore>>,
    pub checkpoints: Arc<Mutex<BakedCheckpointStore>>,
    pub disk_dir: Option<PathBuf>,
    pub disk_max_bytes: u64,
    pub compose_errors: Arc<AtomicU64>,
    pub static_baked_by_layer: Arc<[AtomicU64; LAYER_COUNT]>,
}

pub(super) struct WorkerPool {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    media: Arc<Mutex<DecodedMediaStore>>,
    patches: Arc<Mutex<DecodedPatchStore>>,
    disk_dir: Option<PathBuf>,
    disk_max_bytes: u64,
    prune_state: Arc<Mutex<DiskPruneState>>,
    has_exhausted_failures: Arc<AtomicBool>,
    has_retry_timers: Arc<AtomicBool>,
    handles: Vec<std::thread::JoinHandle<()>>,
    wakeup: photocraft_room_client::WakeupNotifier,
}

impl WorkerPool {
    pub(super) fn start(cfg: WorkerPoolConfig) -> Self {
        let WorkerPoolConfig { threads, scope_gen, view_gen, media, patches, checkpoints, disk_dir, disk_max_bytes, compose_errors, static_baked_by_layer } =
            cfg;
        let worker_count = threads.max(1);
        let max_background_workers = max_background_workers_for_threads(worker_count);
        let prune_state =
            Arc::new(Mutex::new(DiskPruneState { writes_since_prune: 0, last_prune: Some(std::time::Instant::now()), dirty: false, prune_runs: 0 }));
        let last_error_warn = Arc::new(Mutex::new(None));
        let has_exhausted_failures = Arc::new(AtomicBool::new(false));
        let has_retry_timers = Arc::new(AtomicBool::new(false));
        let state = Arc::new((
            Mutex::new(SharedState {
                pending: Vec::new(),
                pending_static_idx: BTreeMap::new(),
                pending_dynamic_idx: BTreeMap::new(),
                completed: VecDeque::new(),
                active_tiles: BTreeSet::new(),
                active_dynamic_tiles: BTreeSet::new(),
                active_jobs: BTreeSet::new(),
                inflight_cancels: BTreeMap::new(),
                inflight_background: 0,
                #[cfg(test)]
                max_observed_inflight_background: 0,
                #[cfg(test)]
                test_background_gate: Arc::new((Mutex::new(false), Condvar::new())),
                latest_dynamic_gen: BTreeMap::new(),
                latest_static_seq: BTreeMap::new(),
                cpu_validated_seqs: BTreeMap::new(),
                retry_ready_at: BTreeMap::new(),
                compose_failures: BTreeMap::new(),
                persistent_compose_errors: BTreeMap::new(),
                failed_tiles: VecDeque::new(),
                #[cfg(test)]
                test_compose_fail_counts: BTreeMap::new(),
                #[cfg(test)]
                test_hold_before_publish: None,
                #[cfg(test)]
                test_held_at_publish: BTreeSet::new(),
                layer_dirty_logs: std::array::from_fn(|_| DirtyLog::default()),
                closed: false,
            }),
            Condvar::new(),
        ));
        let wakeup = photocraft_room_client::WakeupNotifier::default();
        let mut handles = Vec::with_capacity(worker_count);
        for i in 0..worker_count {
            let ctx = WorkerCtx {
                state: Arc::clone(&state),
                scope_gen: Arc::clone(&scope_gen),
                view_gen: Arc::clone(&view_gen),
                media: Arc::clone(&media),
                patches: Arc::clone(&patches),
                checkpoints: Arc::clone(&checkpoints),
                disk_dir: disk_dir.clone(),
                disk_max_bytes,
                run_startup_prune: i == 0 && disk_dir.is_some() && disk_max_bytes > 0,
                max_background_workers,
                prune_state: Arc::clone(&prune_state),
                compose_errors: Arc::clone(&compose_errors),
                static_baked_by_layer: Arc::clone(&static_baked_by_layer),
                has_exhausted_failures: Arc::clone(&has_exhausted_failures),
                has_retry_timers: Arc::clone(&has_retry_timers),
                last_error_warn: Arc::clone(&last_error_warn),
                wakeup: wakeup.clone(),
            };
            if let Ok(handle) = std::thread::Builder::new().name(format!("komaphone-tile-{i}")).spawn(move || worker_loop(ctx)) {
                handles.push(handle);
            }
        }
        Self { state, media, patches, disk_dir, disk_max_bytes, prune_state, has_exhausted_failures, has_retry_timers, handles, wakeup }
    }

    pub(super) fn set_wakeup(&self, wakeup: Arc<dyn Fn() + Send + Sync>) {
        self.wakeup.set(Some(wakeup));
        let has_ready = {
            let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            !guard.completed.is_empty() || !guard.failed_tiles.is_empty()
        };
        if has_ready {
            self.wakeup.wake();
        }
    }

    /// Drop queued (non-inflight) jobs for layers whose bit is set in `hidden_mask`.
    /// Never cancels in-flight jobs or invalidates any cached layer tiles.
    pub(super) fn drop_queued_jobs_for_layers(&self, hidden_mask: u8) {
        if hidden_mask == 0 {
            return;
        }
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let SharedState { pending, active_tiles, active_dynamic_tiles, active_jobs, retry_ready_at, .. } = &mut *guard;
        active_tiles.retain(|k| usize::from(k.layer) >= LAYER_COUNT || (hidden_mask & (1u8 << k.layer)) == 0);
        active_dynamic_tiles.retain(|k| usize::from(k.layer) >= LAYER_COUNT || (hidden_mask & (1u8 << k.layer)) == 0);
        pending.retain(|j| {
            let drop_job = usize::from(j.key.layer) < LAYER_COUNT && (hidden_mask & (1u8 << j.key.layer)) != 0;
            if drop_job {
                j.cancel.store(true, Ordering::Relaxed);
                let jk = job_key(j);
                active_jobs.remove(&jk);
                if matches!(j.kind, JobKind::StaticLayer { .. }) {
                    retry_ready_at.remove(&(j.key, j.validated_seq));
                }
                false
            } else {
                true
            }
        });
        rebuild_pending_indices(&mut guard);
        sync_retry_timers_flag(&guard, &self.has_retry_timers);
    }

    fn set_active_tiles_locked(guard: &mut SharedState, active: BTreeSet<LayerTileKey>, gpu_satisfied: &BTreeSet<LayerTileKey>) {
        let SharedState { pending, active_tiles, active_jobs, inflight_cancels, retry_ready_at, .. } = guard;
        *active_tiles = active;
        pending.retain(|j| {
            let keep = match j.kind {
                JobKind::DynamicLayer { .. } => true,
                JobKind::StaticLayer { .. } => !gpu_satisfied.contains(&j.key) && active_tiles.contains(&j.key),
            };
            if !keep {
                j.cancel.store(true, Ordering::Relaxed);
                active_jobs.remove(&(j.key, j.validated_seq, KIND_STATIC_LAYER, 0));
                retry_ready_at.remove(&(j.key, j.validated_seq));
            }
            keep
        });
        for (&(key, _seq, kind_tag, _sig), cancel) in inflight_cancels.iter() {
            if kind_tag == KIND_STATIC_LAYER && (gpu_satisfied.contains(&key) || !active_tiles.contains(&key)) {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        rebuild_pending_indices(guard);
    }

    #[cfg(test)]
    pub(super) fn set_active_tiles(&self, active: BTreeSet<LayerTileKey>, gpu_satisfied: &BTreeSet<LayerTileKey>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::set_active_tiles_locked(&mut guard, active, gpu_satisfied);
        sync_retry_timers_flag(&guard, &self.has_retry_timers);
    }

    /// Update the active tile set, cancel obsolete queued/inflight static jobs, and enqueue
    /// `jobs` under a single `SharedState` mutex acquisition (`GPU-05`).
    pub(super) fn set_active_and_enqueue_batch(&self, active: BTreeSet<LayerTileKey>, gpu_satisfied: &BTreeSet<LayerTileKey>, jobs: Vec<TileJob>) -> usize {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::set_active_tiles_locked(&mut guard, active, gpu_satisfied);
        let mut added = 0usize;
        let mut wake_count = 0usize;
        if !jobs.is_empty() {
            let mut static_queued = guard.pending_static_idx.len();
            let mut dyn_queued = guard.pending_dynamic_idx.len();
            for job in jobs {
                match Self::enqueue_locked(&mut guard, job, &mut static_queued, &mut dyn_queued) {
                    EnqueueOutcome::Added => {
                        added = added.saturating_add(1);
                        wake_count = wake_count.saturating_add(1);
                    }
                    EnqueueOutcome::PromotedToForeground => {
                        wake_count = wake_count.saturating_add(1);
                    }
                    EnqueueOutcome::Ignored => {}
                }
            }
        }
        sync_retry_timers_flag(&guard, &self.has_retry_timers);
        drop(guard);
        if wake_count == 1 {
            self.state.1.notify_one();
        } else if wake_count > 1 {
            self.state.1.notify_all();
        }
        added
    }

    #[cfg(test)]
    pub(super) fn insert_inflight_cancel_for_test(&self, key: LayerTileKey, seq: u64, is_dynamic: bool, cancel: Arc<AtomicBool>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = if is_dynamic { KIND_DYNAMIC_LAYER } else { KIND_STATIC_LAYER };
        let sig = if is_dynamic { 1 } else { 0 };
        guard.inflight_cancels.insert((key, seq, tag, sig), cancel);
    }

    pub(super) fn set_active_dynamic_tiles(&self, active: BTreeSet<LayerTileKey>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let SharedState { pending, active_dynamic_tiles, active_jobs, .. } = &mut *guard;
        *active_dynamic_tiles = active;
        pending.retain(|j| match j.kind {
            JobKind::StaticLayer { .. } => true,
            JobKind::DynamicLayer { dynamic_sig, .. } => {
                let keep = active_dynamic_tiles.contains(&j.key);
                if !keep {
                    j.cancel.store(true, Ordering::Relaxed);
                    active_jobs.remove(&(j.key, j.validated_seq, KIND_DYNAMIC_LAYER, dynamic_sig));
                }
                keep
            }
        });
        rebuild_pending_indices(&mut guard);
    }

    pub(super) fn cancel_all(&self) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for job in guard.pending.drain(..) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        guard.pending_static_idx.clear();
        guard.pending_dynamic_idx.clear();
        for cancel in guard.inflight_cancels.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        guard.completed.clear();
        guard.active_tiles.clear();
        guard.active_dynamic_tiles.clear();
        guard.active_jobs.clear();
        guard.latest_dynamic_gen.clear();
        guard.latest_static_seq.clear();
        guard.cpu_validated_seqs.clear();
        guard.retry_ready_at.clear();
        guard.compose_failures.clear();
        guard.persistent_compose_errors.clear();
        guard.failed_tiles.clear();
        for dl in &mut guard.layer_dirty_logs {
            dl.reset();
        }
        self.has_exhausted_failures.store(false, Ordering::Release);
        self.has_retry_timers.store(false, Ordering::Release);
    }

    pub(super) fn sync_all_dirty_logs(&self, logs: &[DirtyLog; LAYER_COUNT]) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.layer_dirty_logs = logs.clone();
    }

    /// Synchronize dirty-rect state for ONE specific `layer` without touching any other layer `j != layer`.
    pub(super) fn sync_layer_dirty_log(&self, layer: u8, dirty_log: &DirtyLog, rects: Option<&[WorldRect]>) {
        let l = usize::from(layer);
        if l >= LAYER_COUNT {
            return;
        }
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = guard.layer_dirty_logs.get_mut(l) {
            *slot = dirty_log.clone();
        }
        if rects.is_none() {
            guard.cpu_validated_seqs.retain(|k, _| k.layer != layer);
            guard.compose_failures.retain(|k, _| k.layer != layer);
            guard.persistent_compose_errors.retain(|k, _| k.layer != layer);
            guard.failed_tiles.retain(|(k, _, _)| k.layer != layer);
            guard.retry_ready_at.retain(|(k, _), _| k.layer != layer);
        } else {
            guard.cpu_validated_seqs.retain(|k, seq| k.layer != layer || dirty_log.is_tile_valid(k.tile, *seq));
            guard.compose_failures.retain(|k, rec| k.layer != layer || dirty_log.is_tile_valid(k.tile, rec.validated_seq));
            guard.persistent_compose_errors.retain(|k, (seq, _)| k.layer != layer || dirty_log.is_tile_valid(k.tile, *seq));
            guard.failed_tiles.retain(|(k, seq, _)| k.layer != layer || dirty_log.is_tile_valid(k.tile, *seq));
            guard.retry_ready_at.retain(|(k, seq), _| k.layer != layer || dirty_log.is_tile_valid(k.tile, *seq));
        }
        let SharedState { pending, active_jobs, inflight_cancels, retry_ready_at, .. } = &mut *guard;
        pending.retain(|j| {
            if j.key.layer != layer {
                return true;
            }
            let stale = !dirty_log.is_tile_valid(j.key.tile, j.validated_seq);
            let cancel_job = match &j.kind {
                JobKind::StaticLayer { .. } => stale,
                JobKind::DynamicLayer { .. } => rects.is_none() || stale,
            };
            if cancel_job {
                j.cancel.store(true, Ordering::Relaxed);
                let jk = job_key(j);
                active_jobs.remove(&jk);
                if matches!(j.kind, JobKind::StaticLayer { .. }) {
                    retry_ready_at.remove(&(j.key, j.validated_seq));
                }
                false
            } else {
                true
            }
        });
        for (&(key, validated_seq, kind_tag, _), cancel) in inflight_cancels.iter() {
            if key.layer != layer {
                continue;
            }
            let should_cancel = if rects.is_none() {
                true
            } else if kind_tag == KIND_STATIC_LAYER {
                validated_seq < dirty_log.full_invalidation_seq()
            } else {
                !dirty_log.is_tile_valid(key.tile, validated_seq)
            };
            if should_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        rebuild_pending_indices(&mut guard);
        sync_exhausted_flag(&guard, &self.has_exhausted_failures);
        sync_retry_timers_flag(&guard, &self.has_retry_timers);
    }

    pub(super) fn set_cpu_validated_seq(&self, key: LayerTileKey, seq: u64) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = guard.cpu_validated_seqs.entry(key).or_insert(0);
        if seq > *slot {
            *slot = seq;
        }
    }

    pub(super) fn remove_cpu_validated_seq(&self, key: LayerTileKey) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cpu_validated_seqs.remove(&key);
    }

    fn enqueue_locked(guard: &mut SharedState, job: TileJob, static_queued: &mut usize, dyn_queued: &mut usize) -> EnqueueOutcome {
        let l = usize::from(job.key.layer);
        if l >= LAYER_COUNT {
            return EnqueueOutcome::Ignored;
        }
        match &job.kind {
            JobKind::StaticLayer { .. } => {
                if guard.cpu_validated_seqs.get(&job.key).is_some_and(|&s| s >= job.validated_seq) {
                    return EnqueueOutcome::Ignored;
                }
                if guard.layer_dirty_logs.get(l).is_none_or(|dl| !dl.is_tile_valid(job.key.tile, job.validated_seq)) {
                    return EnqueueOutcome::Ignored;
                }
                if guard.latest_static_seq.get(&job.key).is_some_and(|&s| s > job.validated_seq) {
                    return EnqueueOutcome::Ignored;
                }
                if let Some(failure) = guard.compose_failures.get(&job.key)
                    && failure.validated_seq >= job.validated_seq
                    && (failure.exhausted || guard.active_jobs.contains(&(job.key, failure.validated_seq, KIND_STATIC_LAYER, 0)))
                {
                    return EnqueueOutcome::Ignored;
                }
                let key = (job.key, job.validated_seq, KIND_STATIC_LAYER, 0);
                if guard.active_jobs.contains(&key) {
                    if let Some(&idx) = guard.pending_static_idx.get(&job.key)
                        && let Some(existing) = guard.pending.get_mut(idx)
                        && existing.validated_seq == job.validated_seq
                    {
                        let old_priority = existing.priority;
                        existing.priority = existing.priority.min(job.priority);
                        if is_background_priority(old_priority) && !is_background_priority(existing.priority) {
                            return EnqueueOutcome::PromotedToForeground;
                        }
                    }
                    return EnqueueOutcome::Ignored;
                }
                // Coalesce/replace any queued older `StaticLayer` for the exact same `(tile, layer)` in O(log N).
                let lkey = job.key;
                let new_seq = job.validated_seq;
                if let Some(&old_idx) = guard.pending_static_idx.get(&lkey)
                    && guard.pending.get(old_idx).is_some_and(|j| j.validated_seq < new_seq)
                    && let Some(old) = pending_swap_remove(guard, old_idx)
                {
                    old.cancel.store(true, Ordering::Relaxed);
                    guard.active_jobs.remove(&(old.key, old.validated_seq, KIND_STATIC_LAYER, 0));
                    guard.retry_ready_at.remove(&(old.key, old.validated_seq));
                    *static_queued = static_queued.saturating_sub(1);
                }
                if *static_queued >= MAX_QUEUED_JOBS
                    && matches!(job.priority, JobPriority::ColdCoarse(_) | JobPriority::VisibleActiveLayer(_) | JobPriority::VisibleOtherLayer(_))
                {
                    for (&(in_key, in_seq, in_kind, _), cancel) in guard.inflight_cancels.iter() {
                        if in_kind == KIND_STATIC_LAYER
                            && guard.layer_dirty_logs.get(usize::from(in_key.layer)).is_some_and(|dl| !dl.is_tile_valid(in_key.tile, in_seq))
                        {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    if let Some((evict_idx, _)) = guard
                        .pending
                        .iter()
                        .enumerate()
                        .filter(|(_, j)| {
                            matches!(j.kind, JobKind::StaticLayer { .. }) && matches!(j.priority, JobPriority::Prefetch(_) | JobPriority::OverviewPin(_))
                        })
                        .max_by_key(|(_, j)| job_pop_key(j))
                        && let Some(evicted) = pending_swap_remove(guard, evict_idx)
                    {
                        evicted.cancel.store(true, Ordering::Relaxed);
                        guard.active_jobs.remove(&(evicted.key, evicted.validated_seq, KIND_STATIC_LAYER, 0));
                        guard.retry_ready_at.remove(&(evicted.key, evicted.validated_seq));
                        *static_queued = static_queued.saturating_sub(1);
                    }
                }
                if *static_queued >= MAX_QUEUED_JOBS {
                    return EnqueueOutcome::Ignored;
                }
                guard.latest_static_seq.insert(lkey, new_seq);
                guard.active_jobs.insert(key);
                pending_push(guard, job);
                *static_queued = static_queued.saturating_add(1);
                EnqueueOutcome::Added
            }
            JobKind::DynamicLayer { dynamic_sig, request_gen, .. } => {
                let sig = *dynamic_sig;
                let rgen = *request_gen;
                let lkey = job.key;
                let key = (lkey, job.validated_seq, KIND_DYNAMIC_LAYER, sig);
                if guard.active_jobs.contains(&key) {
                    return EnqueueOutcome::Ignored;
                }
                if let Some(&old_idx) = guard.pending_dynamic_idx.get(&lkey)
                    && let Some(old) = pending_swap_remove(guard, old_idx)
                {
                    old.cancel.store(true, Ordering::Relaxed);
                    let old_jk = job_key(&old);
                    guard.active_jobs.remove(&old_jk);
                    *dyn_queued = dyn_queued.saturating_sub(1);
                }
                if *dyn_queued >= MAX_QUEUED_DYNAMIC_JOBS {
                    return EnqueueOutcome::Ignored;
                }
                guard.latest_dynamic_gen.insert(lkey, rgen);
                guard.active_jobs.insert(key);
                pending_push(guard, job);
                *dyn_queued = dyn_queued.saturating_add(1);
                EnqueueOutcome::Added
            }
        }
    }

    pub(super) fn enqueue(&self, job: TileJob) {
        if usize::from(job.key.layer) >= LAYER_COUNT {
            return;
        }
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut static_queued = guard.pending_static_idx.len();
        let mut dyn_queued = guard.pending_dynamic_idx.len();
        let outcome = Self::enqueue_locked(&mut guard, job, &mut static_queued, &mut dyn_queued);
        sync_retry_timers_flag(&guard, &self.has_retry_timers);
        drop(guard);
        if !matches!(outcome, EnqueueOutcome::Ignored) {
            self.state.1.notify_one();
        }
    }

    pub(super) fn enqueue_batch(&self, jobs: Vec<TileJob>) -> usize {
        if jobs.is_empty() {
            return 0;
        }
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut static_queued = guard.pending_static_idx.len();
        let mut dyn_queued = guard.pending_dynamic_idx.len();
        let mut added = 0usize;
        let mut wake_count = 0usize;
        for job in jobs {
            match Self::enqueue_locked(&mut guard, job, &mut static_queued, &mut dyn_queued) {
                EnqueueOutcome::Added => {
                    added = added.saturating_add(1);
                    wake_count = wake_count.saturating_add(1);
                }
                EnqueueOutcome::PromotedToForeground => {
                    wake_count = wake_count.saturating_add(1);
                }
                EnqueueOutcome::Ignored => {}
            }
        }
        sync_retry_timers_flag(&guard, &self.has_retry_timers);
        drop(guard);
        if wake_count == 1 {
            self.state.1.notify_one();
        } else if wake_count > 1 {
            self.state.1.notify_all();
        }
        added
    }

    pub(super) fn pending_count(&self) -> usize {
        self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_jobs.len()
    }

    pub(super) fn pending_dynamic_count(&self) -> usize {
        self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_jobs.iter().filter(|(_, _, k, _)| *k != KIND_STATIC_LAYER).count()
    }

    pub(super) fn drain_completed(&self) -> Vec<CompletedLayerTile> {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.completed.drain(..).collect()
    }

    pub(super) fn should_accept_completed(&self, done: &CompletedLayerTile, cur_scope_gen: u64, dirty_log: &DirtyLog) -> bool {
        if done.scope_gen != cur_scope_gen {
            return false;
        }
        if done.dynamic_sig.is_some() {
            return dirty_log.is_tile_valid(done.key.tile, done.validated_seq);
        }
        done.validated_seq >= dirty_log.full_invalidation_seq()
    }

    pub(super) fn schedule_followup_static_tile(
        &self,
        key: LayerTileKey,
        priority: JobPriority,
        gens: (u64, u64),
        validated_seq: u64,
        scene: Arc<WorldSceneIndex>,
        is_review: bool,
    ) {
        let (scope_gen, view_gen) = gens;
        let is_active = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_tiles.contains(&key);
        if !is_active {
            return;
        }
        self.enqueue(TileJob {
            priority,
            key,
            scope_gen,
            view_gen,
            validated_seq,
            scene,
            cancel: Arc::new(AtomicBool::new(false)),
            kind: JobKind::StaticLayer { is_review },
        });
    }

    pub(super) fn drain_failed_tiles(&self) -> Vec<(LayerTileKey, u64, String)> {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.failed_tiles.drain(..).collect()
    }

    pub(super) fn persistent_compose_error(&self, key: LayerTileKey) -> Option<(u64, String)> {
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.persistent_compose_errors.get(&key).cloned()
    }

    pub(super) fn is_tile_compose_exhausted(&self, key: LayerTileKey, validated_seq: u64) -> bool {
        if !self.has_exhausted_failures.load(Ordering::Acquire) {
            return false;
        }
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.compose_failures.get(&key).is_some_and(|f| f.exhausted && f.validated_seq >= validated_seq)
    }

    pub(super) fn exhausted_compose_seqs(&self) -> BTreeMap<LayerTileKey, u64> {
        if !self.has_exhausted_failures.load(Ordering::Acquire) {
            return BTreeMap::new();
        }
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.compose_failures.is_empty() {
            return BTreeMap::new();
        }
        guard.compose_failures.iter().filter(|(_, f)| f.exhausted).map(|(&k, f)| (k, f.validated_seq)).collect()
    }

    pub(super) fn next_retry_backoff_remaining(&self) -> Option<std::time::Duration> {
        if !self.has_retry_timers.load(Ordering::Acquire) {
            return None;
        }
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let earliest = guard.retry_ready_at.values().copied().min()?;
        Some(earliest.saturating_duration_since(std::time::Instant::now()).max(std::time::Duration::from_millis(16)))
    }

    pub(super) fn media_store(&self) -> &Arc<Mutex<DecodedMediaStore>> {
        &self.media
    }

    pub(super) fn patch_store(&self) -> &Arc<Mutex<DecodedPatchStore>> {
        &self.patches
    }

    pub(super) fn disk_dir(&self) -> Option<&Path> {
        self.disk_dir.as_deref()
    }

    pub(super) fn disk_max_bytes(&self) -> u64 {
        self.disk_max_bytes
    }

    pub(super) fn prune_state(&self) -> &Arc<Mutex<DiskPruneState>> {
        &self.prune_state
    }

    #[cfg(test)]
    pub(super) fn paused_for_test(
        scope_gen: Arc<AtomicU64>,
        view_gen: Arc<AtomicU64>,
        media: Arc<Mutex<DecodedMediaStore>>,
        disk_dir: Option<PathBuf>,
        disk_max_bytes: u64,
        compose_errors: Arc<AtomicU64>,
    ) -> Self {
        let prune_state =
            Arc::new(Mutex::new(DiskPruneState { writes_since_prune: 0, last_prune: Some(std::time::Instant::now()), dirty: false, prune_runs: 0 }));
        let state = Arc::new((
            Mutex::new(SharedState {
                pending: Vec::new(),
                pending_static_idx: BTreeMap::new(),
                pending_dynamic_idx: BTreeMap::new(),
                completed: VecDeque::new(),
                active_tiles: BTreeSet::new(),
                active_dynamic_tiles: BTreeSet::new(),
                active_jobs: BTreeSet::new(),
                inflight_cancels: BTreeMap::new(),
                inflight_background: 0,
                max_observed_inflight_background: 0,
                test_background_gate: Arc::new((Mutex::new(false), Condvar::new())),
                latest_dynamic_gen: BTreeMap::new(),
                latest_static_seq: BTreeMap::new(),
                cpu_validated_seqs: BTreeMap::new(),
                retry_ready_at: BTreeMap::new(),
                compose_failures: BTreeMap::new(),
                persistent_compose_errors: BTreeMap::new(),
                failed_tiles: VecDeque::new(),
                test_compose_fail_counts: BTreeMap::new(),
                test_hold_before_publish: None,
                test_held_at_publish: BTreeSet::new(),
                layer_dirty_logs: std::array::from_fn(|_| DirtyLog::default()),
                closed: false,
            }),
            Condvar::new(),
        ));
        let _ = (scope_gen, view_gen, compose_errors);
        let patches = Arc::new(Mutex::new(DecodedPatchStore::new(1024 * 1024)));
        Self {
            state,
            media,
            patches,
            disk_dir,
            disk_max_bytes,
            prune_state,
            has_exhausted_failures: Arc::new(AtomicBool::new(false)),
            has_retry_timers: Arc::new(AtomicBool::new(false)),
            wakeup: photocraft_room_client::WakeupNotifier::default(),
            handles: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn pending_tiles_for_static(&self) -> Vec<(LayerTileKey, u64)> {
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending.iter().filter(|j| matches!(j.kind, JobKind::StaticLayer { .. })).map(|j| (j.key, j.validated_seq)).collect()
    }

    #[cfg(test)]
    pub(super) fn pending_static_pop_order(&self) -> Vec<(LayerTileKey, JobPriority)> {
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut jobs: Vec<&TileJob> = guard.pending.iter().filter(|j| matches!(j.kind, JobKind::StaticLayer { .. })).collect();
        jobs.sort_by_key(|j| job_pop_key(j));
        jobs.into_iter().map(|j| (j.key, j.priority)).collect()
    }

    #[cfg(test)]
    pub(super) fn set_test_background_gate(&self, hold: bool) {
        let gate = Arc::clone(&self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).test_background_gate);
        let mut blocked = gate.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *blocked = hold;
        drop(blocked);
        gate.1.notify_all();
    }

    #[cfg(test)]
    pub(super) fn inflight_background_count(&self) -> usize {
        self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).inflight_background
    }

    #[cfg(test)]
    pub(super) fn max_observed_inflight_background(&self) -> usize {
        self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).max_observed_inflight_background
    }

    #[cfg(test)]
    pub(super) fn register_test_inflight_cancel(&self, key: LayerTileKey, validated_seq: u64, cancel: Arc<AtomicBool>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.inflight_cancels.insert((key, validated_seq, KIND_STATIC_LAYER, 0), cancel);
    }

    #[cfg(test)]
    pub(super) fn inject_test_compose_failures(&self, key: LayerTileKey, count: usize) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.test_compose_fail_counts.insert(key, count);
    }

    #[cfg(test)]
    pub(super) fn set_test_hold_before_publish(&self, target: Option<(LayerTileKey, u64)>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.test_hold_before_publish = target;
        if target.is_none() {
            guard.test_held_at_publish.clear();
        }
        self.state.1.notify_all();
    }

    #[cfg(test)]
    pub(super) fn wait_for_test_hold_before_publish(&self, key: LayerTileKey, seq: u64, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.test_held_at_publish.contains(&(key, seq)) {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, _) = self.state.1.wait_timeout(guard, deadline - now).unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = g;
        }
        true
    }

    #[cfg(test)]
    pub(super) fn trigger_test_compose_error(&self, compose_errors: &AtomicU64, key: LayerTileKey, seq: u64) {
        let last_warn = Mutex::new(None);
        record_compose_error(compose_errors, &last_warn, "test", key, seq, &super::err("synthetic compose error"));
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        #[cfg(test)]
        let bg_gate = {
            let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            for job in guard.pending.drain(..) {
                job.cancel.store(true, Ordering::Relaxed);
            }
            guard.pending_static_idx.clear();
            guard.pending_dynamic_idx.clear();
            for cancel in guard.inflight_cancels.values() {
                cancel.store(true, Ordering::Relaxed);
            }
            self.state.1.notify_all();
            Arc::clone(&guard.test_background_gate)
        };
        #[cfg(test)]
        {
            let mut blocked = bg_gate.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            *blocked = false;
            drop(blocked);
            bg_gate.1.notify_all();
        }
        #[cfg(not(test))]
        {
            let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            for job in guard.pending.drain(..) {
                job.cancel.store(true, Ordering::Relaxed);
            }
            guard.pending_static_idx.clear();
            guard.pending_dynamic_idx.clear();
            for cancel in guard.inflight_cancels.values() {
                cancel.store(true, Ordering::Relaxed);
            }
            self.state.1.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
        if let Some(dir) = self.disk_dir.as_deref()
            && self.disk_max_bytes > 0
        {
            let dirty = {
                let mut st = self.prune_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let was_dirty = st.dirty;
                if was_dirty {
                    st.dirty = false;
                    st.writes_since_prune = 0;
                    st.prune_runs = st.prune_runs.saturating_add(1);
                }
                was_dirty
            };
            if dirty {
                prune_disk_dir_if_needed(dir, self.disk_max_bytes);
            }
        }
    }
}

pub(super) fn job_pop_key(job: &TileJob) -> (u8, u128, std::cmp::Reverse<u64>) {
    let rev_seq = std::cmp::Reverse(job.validated_seq);
    match job.priority {
        JobPriority::ColdCoarse(r) => (0, r, rev_seq),
        JobPriority::AnimatedMedia(r) => (1, r, rev_seq),
        JobPriority::VisibleActiveLayer(r) => (2, r, rev_seq),
        JobPriority::VisibleOtherLayer(r) => (3, r, rev_seq),
        JobPriority::DeferredCoarse(r) => (4, r, rev_seq),
        JobPriority::OverviewPin(r) => (5, r, rev_seq),
        JobPriority::Prefetch(r) => (6, r, rev_seq),
    }
}

fn is_static_job_stale(guard: &SharedState, key: LayerTileKey, seq: u64) -> bool {
    let full_seq = guard.layer_dirty_logs.get(usize::from(key.layer)).map_or(u64::MAX, DirtyLog::full_invalidation_seq);
    guard.cpu_validated_seqs.get(&key).is_some_and(|&s| s >= seq) || seq < full_seq
}

fn is_static_job_near_current(guard: &SharedState, key: LayerTileKey, seq: u64) -> bool {
    let valid = guard.layer_dirty_logs.get(usize::from(key.layer)).is_some_and(|dl| dl.is_tile_valid(key.tile, seq));
    !valid || guard.latest_static_seq.get(&key).is_some_and(|&s| s > seq)
}

fn record_compose_error(
    compose_errors: &AtomicU64,
    last_warn: &Mutex<Option<std::time::Instant>>,
    kind_label: &str,
    key: LayerTileKey,
    validated_seq: u64,
    err: &crate::EngineError,
) {
    let count = compose_errors.fetch_add(1, Ordering::Relaxed).saturating_add(1);
    let should_warn = {
        let mut guard = last_warn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(2)) {
            *guard = Some(std::time::Instant::now());
            true
        } else {
            false
        }
    };
    if should_warn {
        eprintln!("komaphone tile compose warning ({kind_label}, key {:?}, seq {validated_seq}, errors={count}): {err}", key);
    }
}

fn worker_loop(ctx: WorkerCtx) {
    if ctx.run_startup_prune
        && let Some(dir) = ctx.disk_dir.as_deref()
        && ctx.disk_max_bytes > 0
        && dir.exists()
    {
        prune_disk_dir_if_needed(dir, ctx.disk_max_bytes);
        let mut st = ctx.prune_state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_prune = Some(std::time::Instant::now());
        st.prune_runs = st.prune_runs.saturating_add(1);
    }
    loop {
        let (job, key, is_background) = {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let idx = loop {
                if guard.closed {
                    return;
                }
                if guard.pending.is_empty() {
                    guard = ctx.state.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                }
                let now = std::time::Instant::now();
                let allow_background = guard.inflight_background < ctx.max_background_workers;
                let best_idx = guard
                    .pending
                    .iter()
                    .enumerate()
                    .filter(|(_, j)| {
                        if !allow_background && is_background_priority(j.priority) {
                            return false;
                        }
                        !matches!(j.kind, JobKind::StaticLayer { .. }) || guard.retry_ready_at.get(&(j.key, j.validated_seq)).is_none_or(|&t| t <= now)
                    })
                    .min_by_key(|(_, j)| job_pop_key(j))
                    .map(|(i, _)| i);
                if let Some(i) = best_idx {
                    break i;
                }
                let next_ready = guard
                    .pending
                    .iter()
                    .filter(|j| allow_background || !is_background_priority(j.priority))
                    .filter_map(|j| guard.retry_ready_at.get(&(j.key, j.validated_seq)).copied())
                    .min();
                if let Some(next_ready) = next_ready {
                    let wait_dur = next_ready.saturating_duration_since(now).max(std::time::Duration::from_millis(1));
                    let (g, _) = ctx.state.1.wait_timeout(guard, wait_dur).unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard = g;
                } else {
                    guard = ctx.state.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            let Some(job) = pending_swap_remove(&mut guard, idx) else {
                continue;
            };
            let key = job_key(&job);
            let is_background = is_background_priority(job.priority);
            if is_background {
                guard.inflight_background = guard.inflight_background.saturating_add(1);
                #[cfg(test)]
                {
                    guard.max_observed_inflight_background = guard.max_observed_inflight_background.max(guard.inflight_background);
                }
            }
            if matches!(job.kind, JobKind::StaticLayer { .. }) {
                guard.retry_ready_at.remove(&(job.key, job.validated_seq));
                sync_retry_timers_flag(&guard, &ctx.has_retry_timers);
            }
            guard.inflight_cancels.insert(key, Arc::clone(&job.cancel));
            (job, key, is_background)
        };
        let _active_guard = ActiveJobGuard { state: Arc::clone(&ctx.state), key, is_background };

        #[cfg(test)]
        if is_background {
            let gate = Arc::clone(&ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).test_background_gate);
            let mut blocked = gate.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while *blocked {
                blocked = gate.1.wait(blocked).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }

        if job.cancel.load(Ordering::Relaxed) || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen {
            continue;
        }
        match &job.kind {
            JobKind::StaticLayer { is_review } => run_static_layer_job(&ctx, &job, *is_review),
            JobKind::DynamicLayer { elapsed_ms, dynamic_sig, request_gen, previews, fast_static_base } => {
                run_dynamic_layer_job(&ctx, &job, *elapsed_ms, *dynamic_sig, *request_gen, previews, fast_static_base.as_ref());
            }
        }
    }
}

fn handle_static_layer_compose_error(ctx: &WorkerCtx, job: &TileJob, is_review: bool, e: &crate::EngineError) {
    record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "static", job.key, job.validated_seq, e);
    let mut published_failure = false;
    {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.closed || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen || is_static_job_stale(&guard, job.key, job.validated_seq) {
            return;
        }
        let err_str = e.to_string();
        let prev_retries = match guard.compose_failures.get(&job.key) {
            Some(rec) if rec.validated_seq >= job.validated_seq => rec.retries_used,
            _ => 0,
        };
        let next_retry = prev_retries.saturating_add(1);
        if next_retry <= MAX_STATIC_COMPOSE_RETRIES {
            let backoff = std::time::Duration::from_millis(10u64 << u32::from(next_retry - 1));
            let ready_at = std::time::Instant::now() + backoff;
            let prev =
                guard.compose_failures.insert(job.key, ComposeFailureEntry { validated_seq: job.validated_seq, retries_used: next_retry, exhausted: false });
            if prev.is_some_and(|f| f.exhausted) {
                sync_exhausted_flag(&guard, &ctx.has_exhausted_failures);
            }
            let valid = guard.layer_dirty_logs.get(usize::from(job.key.layer)).is_some_and(|dl| dl.is_tile_valid(job.key.tile, job.validated_seq));
            let superseded = guard.latest_static_seq.get(&job.key).is_some_and(|&s| s > job.validated_seq) || !valid;
            let static_queued = guard.pending_static_idx.len();
            if !superseded && static_queued < MAX_QUEUED_JOBS && !guard.pending_static_idx.contains_key(&job.key) {
                let key = (job.key, job.validated_seq, KIND_STATIC_LAYER, 0);
                guard.active_jobs.insert(key);
                guard.retry_ready_at.insert((job.key, job.validated_seq), ready_at);
                sync_retry_timers_flag(&guard, &ctx.has_retry_timers);
                pending_push(
                    &mut guard,
                    TileJob {
                        priority: job.priority,
                        key: job.key,
                        scope_gen: job.scope_gen,
                        view_gen: job.view_gen,
                        validated_seq: job.validated_seq,
                        scene: Arc::clone(&job.scene),
                        cancel: Arc::new(AtomicBool::new(false)),
                        kind: JobKind::StaticLayer { is_review },
                    },
                );
                ctx.state.1.notify_one();
            }
        } else {
            guard.compose_failures.insert(job.key, ComposeFailureEntry { validated_seq: job.validated_seq, retries_used: prev_retries, exhausted: true });
            ctx.has_exhausted_failures.store(true, Ordering::Release);
            if guard.persistent_compose_errors.len() >= MAX_PERSISTENT_ERRORS
                && let Some(first_key) = guard.persistent_compose_errors.keys().next().copied()
            {
                guard.persistent_compose_errors.remove(&first_key);
            }
            guard.persistent_compose_errors.insert(job.key, (job.validated_seq, err_str.clone()));
            if guard.failed_tiles.len() >= MAX_PERSISTENT_ERRORS {
                guard.failed_tiles.pop_front();
            }
            guard.failed_tiles.push_back((job.key, job.validated_seq, err_str));
            published_failure = true;
        }
    }
    if published_failure {
        ctx.wakeup.wake();
    }
}

fn run_static_layer_job(ctx: &WorkerCtx, job: &TileJob, is_review: bool) {
    if job.cancel.load(Ordering::Relaxed) {
        return;
    }
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if is_static_job_stale(&guard, job.key, job.validated_seq) {
            return;
        }
        if guard.pending_static_idx.get(&job.key).and_then(|&i| guard.pending.get(i)).is_some_and(|p| p.validated_seq > job.validated_seq) {
            return;
        }
        if ctx.view_gen.load(Ordering::Acquire) != job.view_gen && !guard.active_tiles.contains(&job.key) {
            return;
        }
    }

    #[cfg(test)]
    let inject_fail = {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(rem) = guard.test_compose_fail_counts.get_mut(&job.key)
            && *rem > 0
        {
            *rem -= 1;
            true
        } else {
            false
        }
    };
    #[cfg(not(test))]
    let inject_fail = false;

    let query = job.scene.query_tile_layer(job.key.tile, job.key.layer);
    if !inject_fail && query.is_empty() {
        let mut published = false;
        if !job.cancel.load(Ordering::Relaxed) && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.closed && !job.cancel.load(Ordering::Relaxed) && !is_static_job_stale(&guard, job.key, job.validated_seq) {
                let near_current = is_static_job_near_current(&guard, job.key, job.validated_seq);
                if guard.compose_failures.remove(&job.key).is_some_and(|f| f.exhausted) {
                    sync_exhausted_flag(&guard, &ctx.has_exhausted_failures);
                }
                guard.persistent_compose_errors.remove(&job.key);
                guard.completed.push_back(CompletedLayerTile {
                    key: job.key,
                    priority: job.priority,
                    scope_gen: job.scope_gen,
                    validated_seq: job.validated_seq,
                    near_current,
                    dynamic_sig: None,
                    rgba8: None,
                    pending_assets: 0,
                    rendered_objects: 0,
                    from_disk: false,
                });
                published = true;
            }
        }
        if published {
            ctx.wakeup.wake();
        }
        return;
    }

    if job.cancel.load(Ordering::Relaxed) {
        return;
    }
    let content_hash = ctx.disk_dir.is_some().then(|| job.scene.layer_tile_content_hash(job.key, &query));
    if !inject_fail
        && !job.cancel.load(Ordering::Relaxed)
        && let (Some(dir), Some(hash)) = (ctx.disk_dir.as_deref(), content_hash.as_ref())
        && let Some(rgba8) = read_disk_tile(dir, hash)
    {
        let mut published = false;
        if !job.cancel.load(Ordering::Relaxed) && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.closed && !job.cancel.load(Ordering::Relaxed) && !is_static_job_stale(&guard, job.key, job.validated_seq) {
                let near_current = is_static_job_near_current(&guard, job.key, job.validated_seq);
                if guard.compose_failures.remove(&job.key).is_some_and(|f| f.exhausted) {
                    sync_exhausted_flag(&guard, &ctx.has_exhausted_failures);
                }
                guard.persistent_compose_errors.remove(&job.key);
                guard.completed.push_back(CompletedLayerTile {
                    key: job.key,
                    priority: job.priority,
                    scope_gen: job.scope_gen,
                    validated_seq: job.validated_seq,
                    near_current,
                    dynamic_sig: None,
                    rgba8: Some(Arc::new(rgba8)),
                    pending_assets: 0,
                    rendered_objects: 0,
                    from_disk: true,
                });
                published = true;
            }
        }
        if published {
            ctx.wakeup.wake();
        }
        return;
    }

    let patch_lookup = |hash: super::AssetHash, role: super::PatchAssetRole| {
        let mut store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&hash, role))
    };
    let params = LayerTileComposeParams {
        index: &job.scene,
        key: job.key,
        scope_gen: job.scope_gen,
        validated_seq: job.validated_seq,
        elapsed_ms: 0,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: Some(&patch_lookup),
        allow_parallel_brush: false,
        cancel: Some(&job.cancel),
    };
    let use_checkpoints =
        is_review || matches!(job.priority, JobPriority::AnimatedMedia(_) | JobPriority::VisibleActiveLayer(_) | JobPriority::VisibleOtherLayer(_));
    let checkpoint_ctx = use_checkpoints.then_some(LayerTileCheckpointCtx { store: &ctx.checkpoints, is_review });
    let compose_res = if inject_fail {
        Err(super::err("synthetic static compose failure"))
    } else {
        compose_world_layer_tile_with_checkpoints(&params, &query, checkpoint_ctx, &mut |frame| {
            let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(store.get(&frame.hash))
        })
    };
    let composed = match compose_res {
        Ok(c) => c,
        Err(e) => {
            handle_static_layer_compose_error(ctx, job, is_review, &e);
            return;
        }
    };
    if composed.cancelled || job.cancel.load(Ordering::Relaxed) || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen {
        return;
    }
    if let Some(counter) = ctx.static_baked_by_layer.get(usize::from(job.key.layer)) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
    #[cfg(test)]
    {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.test_hold_before_publish == Some((job.key, job.validated_seq)) {
            guard.test_held_at_publish.insert((job.key, job.validated_seq));
            ctx.state.1.notify_all();
            while guard.test_hold_before_publish == Some((job.key, job.validated_seq)) && !guard.closed {
                guard = ctx.state.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
    let write_disk = {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.closed || job.cancel.load(Ordering::Relaxed) || is_static_job_stale(&guard, job.key, job.validated_seq) {
            return;
        }
        !is_static_job_near_current(&guard, job.key, job.validated_seq)
    };
    let should_persist_disk = !matches!(job.priority, JobPriority::Prefetch(_) | JobPriority::ColdCoarse(_) | JobPriority::DeferredCoarse(_));
    if write_disk
        && should_persist_disk
        && !job.cancel.load(Ordering::Relaxed)
        && composed.pending_assets.is_empty()
        && let Some(bytes) = composed.rgba8.as_deref()
    {
        if is_review {
            ctx.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record_review_disk_write_skipped(job.scope_gen);
        } else if let (Some(hash), Some(dir)) = (content_hash.as_ref(), ctx.disk_dir.as_deref()) {
            write_disk_tile(dir, hash, bytes, ctx.disk_max_bytes, Some(&ctx.prune_state));
        }
    }
    let published = {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.closed
            && !job.cancel.load(Ordering::Relaxed)
            && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen
            && !is_static_job_stale(&guard, job.key, job.validated_seq)
        {
            let near_current = is_static_job_near_current(&guard, job.key, job.validated_seq);
            if guard.compose_failures.remove(&job.key).is_some_and(|f| f.exhausted) {
                sync_exhausted_flag(&guard, &ctx.has_exhausted_failures);
            }
            guard.persistent_compose_errors.remove(&job.key);
            guard.completed.push_back(CompletedLayerTile {
                key: job.key,
                priority: job.priority,
                scope_gen: job.scope_gen,
                validated_seq: job.validated_seq,
                near_current,
                dynamic_sig: None,
                rgba8: composed.rgba8.map(Arc::new),
                pending_assets: composed.pending_assets.len(),
                rendered_objects: composed.rendered_objects,
                from_disk: false,
            });
            true
        } else {
            false
        }
    };
    if published {
        ctx.wakeup.wake();
    }
}

fn run_dynamic_layer_job(
    ctx: &WorkerCtx,
    job: &TileJob,
    elapsed_ms: u64,
    dynamic_sig: u64,
    request_gen: u64,
    previews: &[SharedStroke],
    fast_static_base: Option<&Option<Arc<Vec<u8>>>>,
) {
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.active_dynamic_tiles.contains(&job.key) {
            return;
        }
        if guard.latest_dynamic_gen.get(&job.key).copied().unwrap_or(0) > request_gen {
            return;
        }
    }

    let (rgba8, pending_assets, rendered_objects) = if let Some(base_opt) = fast_static_base {
        let world = job.scene.world();
        let uncommitted: Vec<SharedStroke> = previews.iter().filter(|p| p.visible && !world.strokes.contains_key(&p.stroke.id)).cloned().collect();
        match composite_previews_onto_layer_rgba8(job.key, &uncommitted, None, base_opt.as_deref().map(Vec::as_slice), false) {
            Ok((out, count)) => (out.map(Arc::new), 0usize, count),
            Err(e) => {
                record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "dynamic-fast", job.key, job.validated_seq, &e);
                return;
            }
        }
    } else {
        let patch_lookup = |hash: super::AssetHash, role: super::PatchAssetRole| {
            let mut store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(store.get(&hash, role))
        };
        let params = LayerTileComposeParams {
            index: &job.scene,
            key: job.key,
            scope_gen: job.scope_gen,
            validated_seq: job.validated_seq,
            elapsed_ms,
            previews,
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: false,
            cancel: Some(&job.cancel),
        };
        let query = job.scene.query_tile_layer(job.key.tile, job.key.layer);
        let composed = match compose_world_layer_tile_with_checkpoints(
            &params,
            &query,
            Some(LayerTileCheckpointCtx { store: &ctx.checkpoints, is_review: false }),
            &mut |frame| {
                let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok(store.get(&frame.hash))
            },
        ) {
            Ok(c) => c,
            Err(e) => {
                record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "dynamic", job.key, job.validated_seq, &e);
                return;
            }
        };
        if composed.cancelled {
            return;
        }
        (composed.rgba8.map(Arc::new), composed.pending_assets.len(), composed.rendered_objects)
    };

    if ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen {
        return;
    }
    let published = {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.closed && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen {
            guard.completed.push_back(CompletedLayerTile {
                key: job.key,
                priority: job.priority,
                scope_gen: job.scope_gen,
                validated_seq: job.validated_seq,
                near_current: false,
                dynamic_sig: Some((dynamic_sig, request_gen)),
                rgba8,
                pending_assets,
                rendered_objects,
                from_disk: false,
            });
            true
        } else {
            false
        }
    };
    if published {
        ctx.wakeup.wake();
    }
}

fn hex_hash(hash: &[u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in hash {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub(super) fn read_disk_tile(dir: &Path, hash: &[u8; 32]) -> Option<Vec<u8>> {
    let path = dir.join(format!("{}.ktile", hex_hash(hash)));
    let raw = std::fs::read(&path).ok()?;
    if raw.len() < 40 || raw.get(..8) != Some(DISK_MAGIC.as_slice()) {
        return None;
    }
    let expected = raw.get(8..40)?;
    let compressed = raw.get(40..)?;
    let mut decoder = flate2::read::ZlibDecoder::new(compressed).take((TILE_RGBA_BYTES + 1) as u64);
    let mut out = Vec::with_capacity(TILE_RGBA_BYTES);
    decoder.read_to_end(&mut out).ok()?;
    if out.len() != TILE_RGBA_BYTES {
        return None;
    }
    let actual = blake3::hash(&out);
    if actual.as_bytes().as_slice() != expected {
        return None;
    }
    Some(out)
}

pub(super) fn write_disk_tile(dir: &Path, hash: &[u8; 32], rgba8: &[u8], max_bytes: u64, prune_state: Option<&Mutex<DiskPruneState>>) {
    if max_bytes == 0 || rgba8.len() != TILE_RGBA_BYTES {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    use std::io::Write;
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    if enc.write_all(rgba8).is_err() {
        return;
    }
    let Ok(compressed) = enc.finish() else { return };
    let digest = blake3::hash(rgba8);
    let mut payload = Vec::with_capacity(40 + compressed.len());
    payload.extend_from_slice(DISK_MAGIC);
    payload.extend_from_slice(digest.as_bytes());
    payload.extend_from_slice(&compressed);

    let name = hex_hash(hash);
    let tmp = dir.join(format!("{name}.{}.tmp", std::process::id()));
    let dst = dir.join(format!("{name}.ktile"));
    if std::fs::write(&tmp, &payload).is_ok() {
        let _ = std::fs::rename(&tmp, &dst);
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    let should_prune = match prune_state {
        Some(ps) => {
            let mut st = ps.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.writes_since_prune = st.writes_since_prune.saturating_add(1);
            st.dirty = true;
            let elapsed = st.last_prune.is_none_or(|t| t.elapsed() >= DISK_PRUNE_TIME_CADENCE);
            if st.writes_since_prune >= DISK_PRUNE_WRITE_CADENCE || elapsed {
                st.writes_since_prune = 0;
                st.last_prune = Some(std::time::Instant::now());
                st.dirty = false;
                st.prune_runs = st.prune_runs.saturating_add(1);
                true
            } else {
                false
            }
        }
        None => true,
    };
    if should_prune {
        prune_disk_dir_if_needed(dir, max_bytes);
    }
}

fn prune_disk_dir_if_needed(dir: &Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("ktile") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let len = meta.len();
            total = total.saturating_add(len);
            let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            files.push((modified, len, path));
        }
    }
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(m, _, _)| *m);
    let target = max_bytes.saturating_mul(3) / 4;
    for (_, len, path) in files {
        if total <= target {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

impl super::WorldTileManager {
    /// Install a UI wakeup callback fired whenever a background tile worker publishes a
    /// completed or permanently failed tile. Always invoked after releasing the pool mutex.
    pub fn set_wakeup(&self, wakeup: Arc<dyn Fn() + Send + Sync>) {
        self.pool.set_wakeup(wakeup);
    }
}

#[cfg(test)]
mod wakeup_tests {
    use super::super::{ScheduleViewRequest, ScopeKey, TileBudget, WorldTileManager};
    use super::*;
    use photocraft_scene::{
        CanvasId, OwnerId, Srgba, Stroke, StrokeId, Viewport, coordinates,
        shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState},
        spatial::{select_target_lod, visible_tiles},
    };
    use std::sync::{atomic::AtomicUsize, mpsc};
    use std::time::{Duration, Instant};

    #[test]
    fn tile_worker_pool_invokes_wakeup_without_deadlock_on_completion() {
        let canvas = CanvasId::new(&"1".repeat(32)).unwrap();
        let owner = OwnerId::new(&"2".repeat(32)).unwrap();
        let device = DeviceId::new(&"3".repeat(32)).unwrap();
        let mut world = WorldState::new(canvas, owner, "Wakeup tile test".into()).unwrap();
        world
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new(&"4".repeat(32)).unwrap(),
                    canvas,
                    author: owner,
                    device,
                    sequence: 1,
                    authority_epoch: 1,
                    action: Edit::AddStroke {
                        stroke: Stroke {
                            id: StrokeId::new(&"5".repeat(32)).unwrap(),
                            canvas,
                            owner,
                            revision: 0,
                            anchor: Default::default(),
                            points: vec![[0.0, 0.0], [16.0, 16.0]],
                            width: 4.0,
                            color: Srgba { rgba: [0.1, 0.2, 0.8, 1.0] },
                            erase: false,
                            preserve_alpha: false,
                            brush: None,
                            samples: None,
                            layer: 0,
                        },
                    },
                },
            })
            .unwrap();
        let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let wakes = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::sync_channel::<()>(16);
        let wakes_cb = Arc::clone(&wakes);
        // Re-acquiring `pool.state.0` from inside the wakeup callback proves no mutex is held when firing.
        let pool_state = Arc::clone(&mgr.pool.state);
        mgr.set_wakeup(Arc::new(move || {
            let _guard = pool_state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            wakes_cb.fetch_add(1, Ordering::Relaxed);
            let _ = tx.try_send(());
        }));
        mgr.set_scope(ScopeKey::new(1, "https://example.invalid", owner.as_str(), device.as_str(), canvas, None), index);

        let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, mgr.budget().max_visible_tiles, None).unwrap();
        let tiles = visible_tiles(&view, lod, mgr.budget().max_visible_tiles).unwrap();
        let missing: Vec<LayerTileKey> = tiles.iter().map(|&t| LayerTileKey::new(t, 0)).collect();
        let empty = BTreeSet::new();
        mgr.schedule_view_layers(&ScheduleViewRequest {
            view: &view,
            target_lod: lod,
            visible_tiles: &tiles,
            visible_layer_mask: 1,
            active_layer: 0,
            missing_no_fallback: &missing,
            stale_same_lod: &empty,
            gpu_satisfied: &empty,
            allow_prefetch: false,
        });

        rx.recv_timeout(Duration::from_secs(5)).expect("WorldTileManager::WorkerPool must wake UI immediately on tile completion");
        assert!(wakes.load(Ordering::Relaxed) >= 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut completed = 0usize;
        while Instant::now() < deadline {
            completed += mgr.poll_completed().len();
            if completed > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(completed > 0, "expected completed tiles after wakeup");
    }
}
