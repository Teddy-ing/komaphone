use super::{
    Arc, AtomicBool, AtomicU64, BTreeMap, BTreeSet, DecodedMediaStore, DecodedPatchStore, DirtyLog, DynamicSplitCache, MAX_QUEUED_DYNAMIC_JOBS,
    MAX_QUEUED_JOBS, Ordering, SharedStroke, TILE_RGBA_BYTES, TileComposeParams, TileKey, VecDeque, WorldRect, WorldSceneIndex, compose_world_tile,
    compose_world_tile_shared, warm_dynamic_split_bands,
};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

const DISK_MAGIC: &[u8; 8] = b"KTILE01\0";
const KIND_STATIC: u8 = 0;
const KIND_DYNAMIC: u8 = 1;
const KIND_WARM_SPLIT: u8 = 2;
pub(super) const MAX_STATIC_COMPOSE_RETRIES: u8 = 2;
const MAX_PERSISTENT_ERRORS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum JobPriority {
    LiveSplitWarm(u128),
    ColdCoarse(u128),
    AnimatedMedia(u128),
    VisibleTarget(u128),
    DeferredCoarse(u128),
    LiveSplitPrefetch(u128),
    Prefetch(u128),
}

pub(super) enum JobKind {
    Static,
    Dynamic { elapsed_ms: u64, dynamic_sig: u64, request_gen: u64, previews: Arc<[SharedStroke]> },
    WarmSplitBands { elapsed_ms: u64, warm_sig: u64, active_layer: u8 },
}

pub(super) struct TileJob {
    pub priority: JobPriority,
    pub tile: TileKey,
    pub scope_gen: u64,
    pub view_gen: u64,
    pub validated_seq: u64,
    pub hidden_layers: u8,
    pub scene: Arc<WorldSceneIndex>,
    pub cancel: Arc<AtomicBool>,
    pub kind: JobKind,
}

pub(super) struct CompletedTile {
    pub tile: TileKey,
    pub priority: JobPriority,
    pub scope_gen: u64,
    pub validated_seq: u64,
    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub layers_vis_gen: u64,
    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub near_current: bool,
    pub dynamic_sig: Option<(u64, u64)>,
    pub split_warm_only: bool,
    pub rgba8: Arc<Vec<u8>>,
    pub pending_assets: usize,
    pub device_layers: usize,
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

struct SharedState {
    pending: Vec<TileJob>,
    completed: VecDeque<CompletedTile>,
    active_tiles: BTreeSet<TileKey>,
    active_dynamic_tiles: BTreeSet<TileKey>,
    active_warm_tiles: BTreeSet<TileKey>,
    active_jobs: BTreeSet<(TileKey, u64, u8, u64)>,
    inflight_cancels: BTreeMap<(TileKey, u64, u8, u64), Arc<AtomicBool>>,
    latest_dynamic_gen: BTreeMap<TileKey, u64>,
    latest_static_seq: BTreeMap<TileKey, u64>,
    cpu_validated_seqs: BTreeMap<TileKey, u64>,
    retry_ready_at: BTreeMap<(TileKey, u64), std::time::Instant>,
    compose_failures: BTreeMap<TileKey, ComposeFailureEntry>,
    persistent_compose_errors: BTreeMap<TileKey, (u64, String)>,
    failed_tiles: VecDeque<(TileKey, u64, String)>,
    #[cfg(test)]
    test_compose_fail_counts: BTreeMap<TileKey, usize>,
    #[cfg(test)]
    test_hold_before_publish: Option<(TileKey, u64)>,
    #[cfg(test)]
    test_held_at_publish: BTreeSet<(TileKey, u64)>,
    dirty_log: DirtyLog,
    closed: bool,
}

fn job_key(j: &TileJob) -> (TileKey, u64, u8, u64) {
    let (kind_tag, sig_key) = match &j.kind {
        JobKind::Static => (KIND_STATIC, 0),
        JobKind::Dynamic { dynamic_sig, .. } => (KIND_DYNAMIC, *dynamic_sig),
        JobKind::WarmSplitBands { warm_sig, .. } => (KIND_WARM_SPLIT, *warm_sig),
    };
    (j.tile, j.validated_seq, kind_tag, sig_key)
}

struct ActiveJobGuard {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    key: (TileKey, u64, u8, u64),
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.inflight_cancels.remove(&self.key);
        let still_pending = guard.pending.iter().any(|j| job_key(j) == self.key);
        if !still_pending {
            guard.active_jobs.remove(&self.key);
        }
    }
}

struct WorkerCtx {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    scope_gen: Arc<AtomicU64>,
    view_gen: Arc<AtomicU64>,
    layers_vis_gen: Arc<AtomicU64>,
    media: Arc<Mutex<DecodedMediaStore>>,
    patches: Arc<Mutex<DecodedPatchStore>>,
    split_cache: Arc<Mutex<DynamicSplitCache>>,
    disk_dir: Option<PathBuf>,
    disk_max_bytes: u64,
    prune_state: Arc<Mutex<DiskPruneState>>,
    compose_errors: Arc<AtomicU64>,
    last_error_warn: Arc<Mutex<Option<std::time::Instant>>>,
}

pub(super) struct WorkerPoolConfig {
    pub threads: usize,
    pub scope_gen: Arc<AtomicU64>,
    pub view_gen: Arc<AtomicU64>,
    pub media: Arc<Mutex<DecodedMediaStore>>,
    pub patches: Arc<Mutex<DecodedPatchStore>>,
    pub split_cache: Arc<Mutex<DynamicSplitCache>>,
    pub disk_dir: Option<PathBuf>,
    pub disk_max_bytes: u64,
    pub compose_errors: Arc<AtomicU64>,
}

pub(super) struct WorkerPool {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    layers_vis_gen: Arc<AtomicU64>,
    media: Arc<Mutex<DecodedMediaStore>>,
    patches: Arc<Mutex<DecodedPatchStore>>,
    disk_dir: Option<PathBuf>,
    disk_max_bytes: u64,
    prune_state: Arc<Mutex<DiskPruneState>>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl WorkerPool {
    pub(super) fn start(cfg: WorkerPoolConfig) -> Self {
        let WorkerPoolConfig { threads, scope_gen, view_gen, media, patches, split_cache, disk_dir, disk_max_bytes, compose_errors } = cfg;
        let mut init_prune_runs = 0u64;
        if let Some(dir) = disk_dir.as_deref()
            && disk_max_bytes > 0
            && dir.exists()
        {
            prune_disk_dir_if_needed(dir, disk_max_bytes);
            init_prune_runs = 1;
        }
        let prune_state = Arc::new(Mutex::new(DiskPruneState {
            writes_since_prune: 0,
            last_prune: Some(std::time::Instant::now()),
            dirty: false,
            prune_runs: init_prune_runs,
        }));
        let last_error_warn = Arc::new(Mutex::new(None));
        let layers_vis_gen = Arc::new(AtomicU64::new(1));
        let state = Arc::new((
            Mutex::new(SharedState {
                pending: Vec::new(),
                completed: VecDeque::new(),
                active_tiles: BTreeSet::new(),
                active_dynamic_tiles: BTreeSet::new(),
                active_warm_tiles: BTreeSet::new(),
                active_jobs: BTreeSet::new(),
                inflight_cancels: BTreeMap::new(),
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
                dirty_log: DirtyLog::default(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let mut handles = Vec::with_capacity(threads);
        for i in 0..threads.max(1) {
            let ctx = WorkerCtx {
                state: Arc::clone(&state),
                scope_gen: Arc::clone(&scope_gen),
                view_gen: Arc::clone(&view_gen),
                layers_vis_gen: Arc::clone(&layers_vis_gen),
                media: Arc::clone(&media),
                patches: Arc::clone(&patches),
                split_cache: Arc::clone(&split_cache),
                disk_dir: disk_dir.clone(),
                disk_max_bytes,
                prune_state: Arc::clone(&prune_state),
                compose_errors: Arc::clone(&compose_errors),
                last_error_warn: Arc::clone(&last_error_warn),
            };
            if let Ok(handle) = std::thread::Builder::new().name(format!("komaphone-tile-{i}")).spawn(move || worker_loop(ctx)) {
                handles.push(handle);
            }
        }
        Self { state, layers_vis_gen, media, patches, disk_dir, disk_max_bytes, prune_state, handles }
    }

    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub(super) fn set_layers_vis_gen(&self, layers_vis_gen: u64) {
        let prev = self.layers_vis_gen.swap(layers_vis_gen, Ordering::AcqRel);
        if prev != layers_vis_gen {
            let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for job in guard.pending.drain(..) {
                job.cancel.store(true, Ordering::Relaxed);
            }
            for cancel in guard.inflight_cancels.values() {
                cancel.store(true, Ordering::Relaxed);
            }
            guard.active_jobs.clear();
            guard.retry_ready_at.clear();
            guard.compose_failures.clear();
            guard.persistent_compose_errors.clear();
            guard.failed_tiles.clear();
            self.state.1.notify_all();
        }
    }

    pub(super) fn set_active_tiles(&self, active: BTreeSet<TileKey>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let SharedState { pending, active_tiles, active_jobs, retry_ready_at, .. } = &mut *guard;
        *active_tiles = active;
        pending.retain(|j| {
            let keep = match j.kind {
                JobKind::Dynamic { .. } | JobKind::WarmSplitBands { .. } => true,
                JobKind::Static => active_tiles.contains(&j.tile) || matches!(j.priority, JobPriority::ColdCoarse(_)),
            };
            if !keep {
                j.cancel.store(true, Ordering::Relaxed);
                active_jobs.remove(&(j.tile, j.validated_seq, KIND_STATIC, 0));
                retry_ready_at.remove(&(j.tile, j.validated_seq));
            }
            keep
        });
    }

    pub(super) fn set_active_dynamic_tiles(&self, active: BTreeSet<TileKey>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let SharedState { pending, active_dynamic_tiles, active_jobs, .. } = &mut *guard;
        *active_dynamic_tiles = active;
        pending.retain(|j| match j.kind {
            JobKind::Static | JobKind::WarmSplitBands { .. } => true,
            JobKind::Dynamic { dynamic_sig, .. } => {
                let keep = active_dynamic_tiles.contains(&j.tile);
                if !keep {
                    j.cancel.store(true, Ordering::Relaxed);
                    active_jobs.remove(&(j.tile, j.validated_seq, KIND_DYNAMIC, dynamic_sig));
                }
                keep
            }
        });
    }

    pub(super) fn set_active_warm_tiles(&self, active: BTreeSet<TileKey>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let SharedState { pending, active_warm_tiles, active_jobs, .. } = &mut *guard;
        *active_warm_tiles = active;
        pending.retain(|j| match j.kind {
            JobKind::Static | JobKind::Dynamic { .. } => true,
            JobKind::WarmSplitBands { warm_sig, .. } => {
                let keep = active_warm_tiles.contains(&j.tile);
                if !keep {
                    j.cancel.store(true, Ordering::Relaxed);
                    active_jobs.remove(&(j.tile, j.validated_seq, KIND_WARM_SPLIT, warm_sig));
                }
                keep
            }
        });
    }

    pub(super) fn cancel_all(&self) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for job in guard.pending.drain(..) {
            job.cancel.store(true, Ordering::Relaxed);
        }
        for cancel in guard.inflight_cancels.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        guard.completed.clear();
        guard.active_tiles.clear();
        guard.active_dynamic_tiles.clear();
        guard.active_warm_tiles.clear();
        guard.active_jobs.clear();
        guard.latest_dynamic_gen.clear();
        guard.latest_static_seq.clear();
        guard.cpu_validated_seqs.clear();
        guard.retry_ready_at.clear();
        guard.compose_failures.clear();
        guard.persistent_compose_errors.clear();
        guard.failed_tiles.clear();
        guard.dirty_log.reset();
    }

    pub(super) fn sync_dirty_log(&self, dirty_log: &DirtyLog, rects: Option<&[WorldRect]>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.dirty_log = dirty_log.clone();
        if rects.is_none() {
            guard.cpu_validated_seqs.clear();
            guard.compose_failures.clear();
            guard.persistent_compose_errors.clear();
            guard.failed_tiles.clear();
            guard.retry_ready_at.clear();
        } else {
            let dl = guard.dirty_log.clone();
            guard.cpu_validated_seqs.retain(|tile, seq| dl.is_tile_valid(*tile, *seq));
            guard.compose_failures.retain(|tile, rec| dl.is_tile_valid(*tile, rec.validated_seq));
            guard.persistent_compose_errors.retain(|tile, (seq, _)| dl.is_tile_valid(*tile, *seq));
            guard.failed_tiles.retain(|(tile, seq, _)| dl.is_tile_valid(*tile, *seq));
            guard.retry_ready_at.retain(|(tile, seq), _| dl.is_tile_valid(*tile, *seq));
        }
        let SharedState { pending, active_jobs, inflight_cancels, retry_ready_at, dirty_log: dl, .. } = &mut *guard;
        pending.retain(|j| {
            let stale = !dl.is_tile_valid(j.tile, j.validated_seq);
            let cancel_job = match &j.kind {
                JobKind::Static => stale,
                JobKind::Dynamic { .. } | JobKind::WarmSplitBands { .. } => rects.is_none() || stale,
            };
            if cancel_job {
                j.cancel.store(true, Ordering::Relaxed);
                let (kind_tag, sig_key) = match &j.kind {
                    JobKind::Static => (KIND_STATIC, 0),
                    JobKind::Dynamic { dynamic_sig, .. } => (KIND_DYNAMIC, *dynamic_sig),
                    JobKind::WarmSplitBands { warm_sig, .. } => (KIND_WARM_SPLIT, *warm_sig),
                };
                active_jobs.remove(&(j.tile, j.validated_seq, kind_tag, sig_key));
                if kind_tag == KIND_STATIC {
                    retry_ready_at.remove(&(j.tile, j.validated_seq));
                }
                false
            } else {
                true
            }
        });
        for (&(tile, validated_seq, kind_tag, _), cancel) in inflight_cancels.iter() {
            let should_cancel = if rects.is_none() {
                true
            } else if kind_tag == KIND_STATIC {
                validated_seq < dl.full_invalidation_seq()
            } else {
                !dl.is_tile_valid(tile, validated_seq)
            };
            if should_cancel {
                cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn set_cpu_validated_seq(&self, tile: TileKey, seq: u64) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = guard.cpu_validated_seqs.entry(tile).or_insert(0);
        if seq > *slot {
            *slot = seq;
        }
    }

    pub(super) fn remove_cpu_validated_seq(&self, tile: TileKey) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cpu_validated_seqs.remove(&tile);
    }

    pub(super) fn enqueue(&self, job: TileJob) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match &job.kind {
            JobKind::Static => {
                if guard.cpu_validated_seqs.get(&job.tile).is_some_and(|&s| s >= job.validated_seq) {
                    return;
                }
                if !guard.dirty_log.is_tile_valid(job.tile, job.validated_seq) {
                    return;
                }
                if guard.latest_static_seq.get(&job.tile).is_some_and(|&s| s > job.validated_seq) {
                    return;
                }
                if let Some(failure) = guard.compose_failures.get(&job.tile)
                    && failure.validated_seq >= job.validated_seq
                    && (failure.exhausted || guard.active_jobs.contains(&(job.tile, failure.validated_seq, KIND_STATIC, 0)))
                {
                    return;
                }
                let key = (job.tile, job.validated_seq, KIND_STATIC, 0);
                if guard.active_jobs.contains(&key) {
                    if let Some(existing) =
                        guard.pending.iter_mut().find(|j| matches!(j.kind, JobKind::Static) && j.tile == job.tile && j.validated_seq == job.validated_seq)
                    {
                        existing.priority = existing.priority.min(job.priority);
                    }
                    return;
                }
                // Coalesce/replace any queued older `JobKind::Static` for the exact same `(lod, tx, ty)`.
                let tile = job.tile;
                let new_seq = job.validated_seq;
                let SharedState { pending, active_jobs, latest_static_seq, retry_ready_at, inflight_cancels, dirty_log, .. } = &mut *guard;
                pending.retain(|j| {
                    if matches!(j.kind, JobKind::Static) && j.tile == tile && j.validated_seq < new_seq {
                        j.cancel.store(true, Ordering::Relaxed);
                        active_jobs.remove(&(j.tile, j.validated_seq, KIND_STATIC, 0));
                        retry_ready_at.remove(&(j.tile, j.validated_seq));
                        false
                    } else {
                        true
                    }
                });
                let mut static_queued = pending.iter().filter(|j| matches!(j.kind, JobKind::Static)).count();
                if static_queued >= MAX_QUEUED_JOBS && matches!(job.priority, JobPriority::ColdCoarse(_) | JobPriority::VisibleTarget(_)) {
                    for (&(in_tile, in_seq, in_kind, _), cancel) in inflight_cancels.iter() {
                        if in_kind == KIND_STATIC && !dirty_log.is_tile_valid(in_tile, in_seq) {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    if let Some((evict_idx, _)) = pending
                        .iter()
                        .enumerate()
                        .filter(|(_, j)| matches!(j.kind, JobKind::Static) && matches!(j.priority, JobPriority::Prefetch(_)))
                        .max_by_key(|(_, j)| job_pop_key(j))
                    {
                        let evicted = pending.swap_remove(evict_idx);
                        evicted.cancel.store(true, Ordering::Relaxed);
                        active_jobs.remove(&(evicted.tile, evicted.validated_seq, KIND_STATIC, 0));
                        retry_ready_at.remove(&(evicted.tile, evicted.validated_seq));
                        static_queued = static_queued.saturating_sub(1);
                    }
                }
                if static_queued >= MAX_QUEUED_JOBS {
                    return;
                }
                latest_static_seq.insert(tile, new_seq);
                active_jobs.insert(key);
                pending.push(job);
                self.state.1.notify_one();
            }
            JobKind::Dynamic { dynamic_sig, request_gen, .. } => {
                let sig = *dynamic_sig;
                let rgen = *request_gen;
                let tile = job.tile;
                let key = (tile, job.validated_seq, KIND_DYNAMIC, sig);
                if guard.active_jobs.contains(&key) {
                    return;
                }
                // Coalesce/cancel any older queued dynamic job for the same tile so animation
                // ticks and rapid peer updates never build an unbounded stale backlog.
                let SharedState { pending, active_jobs, latest_dynamic_gen, .. } = &mut *guard;
                pending.retain(|j| match j.kind {
                    JobKind::Dynamic { dynamic_sig: old_sig, .. } if j.tile == tile => {
                        j.cancel.store(true, Ordering::Relaxed);
                        active_jobs.remove(&(j.tile, j.validated_seq, KIND_DYNAMIC, old_sig));
                        false
                    }
                    _ => true,
                });
                let dyn_queued = pending.iter().filter(|j| matches!(j.kind, JobKind::Dynamic { .. })).count();
                if dyn_queued >= MAX_QUEUED_DYNAMIC_JOBS {
                    return;
                }
                latest_dynamic_gen.insert(tile, rgen);
                active_jobs.insert(key);
                pending.push(job);
                self.state.1.notify_one();
            }
            JobKind::WarmSplitBands { warm_sig, .. } => {
                let sig = *warm_sig;
                let tile = job.tile;
                let key = (tile, job.validated_seq, KIND_WARM_SPLIT, sig);
                if guard.active_jobs.contains(&key) {
                    // Promote an already-queued prefetch job to urgent if needed.
                    if matches!(job.priority, JobPriority::LiveSplitWarm(_))
                        && let Some(existing) =
                            guard.pending.iter_mut().find(|j| j.tile == tile && matches!(j.kind, JobKind::WarmSplitBands { warm_sig: s, .. } if s == sig))
                    {
                        existing.priority = existing.priority.min(job.priority);
                    }
                    return;
                }
                let SharedState { pending, active_jobs, .. } = &mut *guard;
                pending.retain(|j| match j.kind {
                    JobKind::WarmSplitBands { warm_sig: old_sig, .. } if j.tile == tile => {
                        j.cancel.store(true, Ordering::Relaxed);
                        active_jobs.remove(&(j.tile, j.validated_seq, KIND_WARM_SPLIT, old_sig));
                        false
                    }
                    _ => true,
                });
                let warm_queued = pending.iter().filter(|j| matches!(j.kind, JobKind::WarmSplitBands { .. })).count();
                if warm_queued >= MAX_QUEUED_DYNAMIC_JOBS {
                    return;
                }
                active_jobs.insert(key);
                pending.push(job);
                self.state.1.notify_one();
            }
        }
    }

    pub(super) fn pending_count(&self) -> usize {
        self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_jobs.len()
    }

    pub(super) fn pending_dynamic_count(&self) -> usize {
        self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_jobs.iter().filter(|(_, _, k, _)| *k != KIND_STATIC).count()
    }

    pub(super) fn drain_completed(&self) -> Vec<CompletedTile> {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.completed.drain(..).collect()
    }

    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub(super) fn should_accept_completed(&self, done: &CompletedTile, cur_scope_gen: u64, cur_layers_vis_gen: u64, dirty_log: &DirtyLog) -> bool {
        if done.scope_gen != cur_scope_gen || done.layers_vis_gen != cur_layers_vis_gen {
            return false;
        }
        if done.split_warm_only || done.dynamic_sig.is_some() {
            return dirty_log.is_tile_valid(done.tile, done.validated_seq);
        }
        done.validated_seq >= dirty_log.full_invalidation_seq()
    }

    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    #[allow(clippy::too_many_arguments)]
    pub(super) fn schedule_followup_static_tile(
        &self,
        tile: TileKey,
        priority: JobPriority,
        scope_gen: u64,
        view_gen: u64,
        validated_seq: u64,
        hidden_layers: u8,
        scene: Arc<WorldSceneIndex>,
    ) {
        let is_active = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_tiles.contains(&tile);
        if !is_active {
            return;
        }
        self.enqueue(TileJob {
            priority,
            tile,
            scope_gen,
            view_gen,
            validated_seq,
            hidden_layers,
            scene,
            cancel: Arc::new(AtomicBool::new(false)),
            kind: JobKind::Static,
        });
    }

    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub(super) fn drain_failed_tiles(&self) -> Vec<(TileKey, u64, String)> {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.failed_tiles.drain(..).collect()
    }

    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub(super) fn persistent_compose_error(&self, tile: TileKey) -> Option<(u64, String)> {
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.persistent_compose_errors.get(&tile).cloned()
    }

    #[allow(dead_code)] // Coordinator seam for manager/mod.rs
    pub(super) fn is_tile_compose_exhausted(&self, tile: TileKey, validated_seq: u64) -> bool {
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.compose_failures.get(&tile).is_some_and(|f| f.exhausted && f.validated_seq >= validated_seq)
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
        _split_cache: Arc<Mutex<DynamicSplitCache>>,
        disk_dir: Option<PathBuf>,
        disk_max_bytes: u64,
        compose_errors: Arc<AtomicU64>,
    ) -> Self {
        let prune_state =
            Arc::new(Mutex::new(DiskPruneState { writes_since_prune: 0, last_prune: Some(std::time::Instant::now()), dirty: false, prune_runs: 0 }));
        let layers_vis_gen = Arc::new(AtomicU64::new(1));
        let state = Arc::new((
            Mutex::new(SharedState {
                pending: Vec::new(),
                completed: VecDeque::new(),
                active_tiles: BTreeSet::new(),
                active_dynamic_tiles: BTreeSet::new(),
                active_warm_tiles: BTreeSet::new(),
                active_jobs: BTreeSet::new(),
                inflight_cancels: BTreeMap::new(),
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
                dirty_log: DirtyLog::default(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let _ = (scope_gen, view_gen, compose_errors);
        let patches = Arc::new(Mutex::new(DecodedPatchStore::new(1024 * 1024)));
        Self { state, layers_vis_gen, media, patches, disk_dir, disk_max_bytes, prune_state, handles: Vec::new() }
    }

    #[cfg(test)]
    pub(super) fn pending_tiles_for_static(&self) -> Vec<(TileKey, u64)> {
        let guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending.iter().filter(|j| matches!(j.kind, JobKind::Static)).map(|j| (j.tile, j.validated_seq)).collect()
    }

    #[cfg(test)]
    pub(super) fn register_test_inflight_cancel(&self, tile: TileKey, validated_seq: u64, cancel: Arc<AtomicBool>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.inflight_cancels.insert((tile, validated_seq, KIND_STATIC, 0), cancel);
    }

    #[cfg(test)]
    pub(super) fn inject_test_compose_failures(&self, tile: TileKey, count: usize) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.test_compose_fail_counts.insert(tile, count);
    }

    #[cfg(test)]
    pub(super) fn set_test_hold_before_publish(&self, target: Option<(TileKey, u64)>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.test_hold_before_publish = target;
        if target.is_none() {
            guard.test_held_at_publish.clear();
        }
        self.state.1.notify_all();
    }

    #[cfg(test)]
    pub(super) fn wait_for_test_hold_before_publish(&self, tile: TileKey, seq: u64, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while !guard.test_held_at_publish.contains(&(tile, seq)) {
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
    pub(super) fn trigger_test_compose_error(&self, compose_errors: &AtomicU64, tile: TileKey, seq: u64) {
        let last_warn = Mutex::new(None);
        record_compose_error(compose_errors, &last_warn, "test", tile, seq, &super::err("synthetic compose error"));
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            for job in guard.pending.drain(..) {
                job.cancel.store(true, Ordering::Relaxed);
            }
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

fn job_pop_key(job: &TileJob) -> (u8, std::cmp::Reverse<u64>, u128) {
    let rev_seq = std::cmp::Reverse(job.validated_seq);
    match job.priority {
        JobPriority::LiveSplitWarm(r) => (0, rev_seq, r),
        JobPriority::ColdCoarse(r) => (1, rev_seq, r),
        JobPriority::AnimatedMedia(r) => (2, rev_seq, r),
        JobPriority::VisibleTarget(r) => (3, rev_seq, r),
        JobPriority::DeferredCoarse(r) => (4, rev_seq, r),
        JobPriority::LiveSplitPrefetch(r) => (5, rev_seq, r),
        JobPriority::Prefetch(r) => (6, rev_seq, r),
    }
}

fn is_static_job_stale(guard: &SharedState, tile: TileKey, seq: u64) -> bool {
    guard.cpu_validated_seqs.get(&tile).is_some_and(|&s| s >= seq) || seq < guard.dirty_log.full_invalidation_seq()
}

fn is_static_job_near_current(guard: &SharedState, tile: TileKey, seq: u64) -> bool {
    !guard.dirty_log.is_tile_valid(tile, seq) || guard.latest_static_seq.get(&tile).is_some_and(|&s| s > seq)
}

fn record_compose_error(
    compose_errors: &AtomicU64,
    last_warn: &Mutex<Option<std::time::Instant>>,
    kind_label: &str,
    tile: TileKey,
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
        eprintln!("komaphone tile compose warning ({kind_label}, tile {:?}, seq {validated_seq}, errors={count}): {err}", tile);
    }
}

fn worker_loop(ctx: WorkerCtx) {
    loop {
        let (job, key, job_layers_vis_gen) = {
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
                let best_idx = guard
                    .pending
                    .iter()
                    .enumerate()
                    .filter(|(_, j)| !matches!(j.kind, JobKind::Static) || guard.retry_ready_at.get(&(j.tile, j.validated_seq)).is_none_or(|&t| t <= now))
                    .min_by_key(|(_, j)| job_pop_key(j))
                    .map(|(i, _)| i);
                if let Some(i) = best_idx {
                    break i;
                }
                let next_ready = guard.pending.iter().filter_map(|j| guard.retry_ready_at.get(&(j.tile, j.validated_seq)).copied()).min().unwrap_or(now);
                let wait_dur = next_ready.saturating_duration_since(now).max(std::time::Duration::from_millis(1));
                let (g, _) = ctx.state.1.wait_timeout(guard, wait_dur).unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = g;
            };
            let job = guard.pending.swap_remove(idx);
            let key = job_key(&job);
            if matches!(job.kind, JobKind::Static) {
                guard.retry_ready_at.remove(&(job.tile, job.validated_seq));
            }
            guard.inflight_cancels.insert(key, Arc::clone(&job.cancel));
            let lvg = ctx.layers_vis_gen.load(Ordering::Acquire);
            (job, key, lvg)
        };
        let _active_guard = ActiveJobGuard { state: Arc::clone(&ctx.state), key };

        if job.cancel.load(Ordering::Relaxed)
            || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen
            || ctx.layers_vis_gen.load(Ordering::Acquire) != job_layers_vis_gen
        {
            continue;
        }
        match &job.kind {
            JobKind::Static => run_static_job(&ctx, &job, job_layers_vis_gen),
            JobKind::Dynamic { elapsed_ms, dynamic_sig, request_gen, previews } => {
                run_dynamic_job(&ctx, &job, job_layers_vis_gen, *elapsed_ms, *dynamic_sig, *request_gen, previews);
            }
            JobKind::WarmSplitBands { elapsed_ms, active_layer, .. } => {
                run_warm_split_job(&ctx, &job, job_layers_vis_gen, *elapsed_ms, *active_layer);
            }
        }
    }
}

fn run_static_job(ctx: &WorkerCtx, job: &TileJob, job_layers_vis_gen: u64) {
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if is_static_job_stale(&guard, job.tile, job.validated_seq) {
            return;
        }
        if guard.pending.iter().any(|p| matches!(p.kind, JobKind::Static) && p.tile == job.tile && p.validated_seq > job.validated_seq) {
            return;
        }
        if ctx.view_gen.load(Ordering::Acquire) != job.view_gen
            && !matches!(job.priority, JobPriority::ColdCoarse(_))
            && !guard.active_tiles.contains(&job.tile)
        {
            return;
        }
    }

    let query = job.scene.query_tile(job.tile);
    let content_hash = job.scene.tile_content_hash_for_view(job.tile, &query, job.hidden_layers);
    if let Some(dir) = ctx.disk_dir.as_deref()
        && let Some(rgba8) = read_disk_tile(dir, &content_hash)
    {
        if ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen && ctx.layers_vis_gen.load(Ordering::Acquire) == job_layers_vis_gen {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.closed && !is_static_job_stale(&guard, job.tile, job.validated_seq) {
                let near_current = is_static_job_near_current(&guard, job.tile, job.validated_seq);
                guard.compose_failures.remove(&job.tile);
                guard.persistent_compose_errors.remove(&job.tile);
                guard.completed.push_back(CompletedTile {
                    tile: job.tile,
                    priority: job.priority,
                    scope_gen: job.scope_gen,
                    validated_seq: job.validated_seq,
                    layers_vis_gen: job_layers_vis_gen,
                    near_current,
                    dynamic_sig: None,
                    split_warm_only: false,
                    rgba8: Arc::new(rgba8),
                    pending_assets: 0,
                    device_layers: 0,
                    rendered_objects: 0,
                    from_disk: true,
                });
            }
        }
        return;
    }

    let patch_lookup = |hash: super::AssetHash, role: super::PatchAssetRole| {
        let mut store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&hash, role))
    };
    let params = TileComposeParams {
        index: &job.scene,
        tile: job.tile,
        scope_gen: job.scope_gen,
        validated_seq: job.validated_seq,
        elapsed_ms: 0,
        hidden_layers: job.hidden_layers,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: Some(&patch_lookup),
        allow_parallel_brush: false,
        cancel: Some(&job.cancel),
    };
    let compose_res = {
        #[cfg(test)]
        let inject_fail = {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(rem) = guard.test_compose_fail_counts.get_mut(&job.tile)
                && *rem > 0
            {
                *rem -= 1;
                true
            } else {
                false
            }
        };
        #[cfg(test)]
        if inject_fail {
            Err(super::err("synthetic static compose failure"))
        } else {
            compose_world_tile(&params, None, &mut |frame| {
                let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                Ok(store.get(&frame.hash))
            })
        }
        #[cfg(not(test))]
        compose_world_tile(&params, None, &mut |frame| {
            let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(store.get(&frame.hash))
        })
    };
    let composed = match compose_res {
        Ok(c) => c,
        Err(e) => {
            record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "static", job.tile, job.validated_seq, &e);
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.closed
                || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen
                || ctx.layers_vis_gen.load(Ordering::Acquire) != job_layers_vis_gen
                || is_static_job_stale(&guard, job.tile, job.validated_seq)
            {
                return;
            }
            let err_str = e.to_string();
            let prev_retries = match guard.compose_failures.get(&job.tile) {
                Some(rec) if rec.validated_seq >= job.validated_seq => rec.retries_used,
                _ => 0,
            };
            let next_retry = prev_retries.saturating_add(1);
            if next_retry <= MAX_STATIC_COMPOSE_RETRIES {
                let backoff = std::time::Duration::from_millis(10u64 << u32::from(next_retry - 1));
                let ready_at = std::time::Instant::now() + backoff;
                guard.compose_failures.insert(job.tile, ComposeFailureEntry { validated_seq: job.validated_seq, retries_used: next_retry, exhausted: false });
                let superseded = guard.latest_static_seq.get(&job.tile).is_some_and(|&s| s > job.validated_seq)
                    || !guard.dirty_log.is_tile_valid(job.tile, job.validated_seq);
                let static_queued = guard.pending.iter().filter(|j| matches!(j.kind, JobKind::Static)).count();
                if !superseded && static_queued < MAX_QUEUED_JOBS {
                    let key = (job.tile, job.validated_seq, KIND_STATIC, 0);
                    guard.active_jobs.insert(key);
                    guard.retry_ready_at.insert((job.tile, job.validated_seq), ready_at);
                    guard.pending.push(TileJob {
                        priority: job.priority,
                        tile: job.tile,
                        scope_gen: job.scope_gen,
                        view_gen: job.view_gen,
                        validated_seq: job.validated_seq,
                        hidden_layers: job.hidden_layers,
                        scene: Arc::clone(&job.scene),
                        cancel: Arc::new(AtomicBool::new(false)),
                        kind: JobKind::Static,
                    });
                    ctx.state.1.notify_one();
                }
            } else {
                guard.compose_failures.insert(job.tile, ComposeFailureEntry { validated_seq: job.validated_seq, retries_used: prev_retries, exhausted: true });
                if guard.persistent_compose_errors.len() >= MAX_PERSISTENT_ERRORS
                    && let Some(first_key) = guard.persistent_compose_errors.keys().next().copied()
                {
                    guard.persistent_compose_errors.remove(&first_key);
                }
                guard.persistent_compose_errors.insert(job.tile, (job.validated_seq, err_str.clone()));
                if guard.failed_tiles.len() >= MAX_PERSISTENT_ERRORS {
                    guard.failed_tiles.pop_front();
                }
                guard.failed_tiles.push_back((job.tile, job.validated_seq, err_str));
            }
            return;
        }
    };
    if composed.cancelled || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen || ctx.layers_vis_gen.load(Ordering::Acquire) != job_layers_vis_gen {
        return;
    }
    #[cfg(test)]
    {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.test_hold_before_publish == Some((job.tile, job.validated_seq)) {
            guard.test_held_at_publish.insert((job.tile, job.validated_seq));
            ctx.state.1.notify_all();
            while guard.test_hold_before_publish == Some((job.tile, job.validated_seq)) && !guard.closed {
                guard = ctx.state.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }
    let write_disk = {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.closed || is_static_job_stale(&guard, job.tile, job.validated_seq) {
            return;
        }
        !is_static_job_near_current(&guard, job.tile, job.validated_seq)
    };
    if write_disk
        && composed.pending_assets.is_empty()
        && let Some(dir) = ctx.disk_dir.as_deref()
    {
        write_disk_tile(dir, &content_hash, &composed.rgba8, ctx.disk_max_bytes, Some(&ctx.prune_state));
    }
    let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.closed
        && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen
        && ctx.layers_vis_gen.load(Ordering::Acquire) == job_layers_vis_gen
        && !is_static_job_stale(&guard, job.tile, job.validated_seq)
    {
        let near_current = is_static_job_near_current(&guard, job.tile, job.validated_seq);
        guard.compose_failures.remove(&job.tile);
        guard.persistent_compose_errors.remove(&job.tile);
        guard.completed.push_back(CompletedTile {
            tile: job.tile,
            priority: job.priority,
            scope_gen: job.scope_gen,
            validated_seq: job.validated_seq,
            layers_vis_gen: job_layers_vis_gen,
            near_current,
            dynamic_sig: None,
            split_warm_only: false,
            rgba8: Arc::new(composed.rgba8),
            pending_assets: composed.pending_assets.len(),
            device_layers: composed.device_layers,
            rendered_objects: composed.rendered_objects,
            from_disk: false,
        });
    }
}

fn run_dynamic_job(ctx: &WorkerCtx, job: &TileJob, job_layers_vis_gen: u64, elapsed_ms: u64, dynamic_sig: u64, request_gen: u64, previews: &[SharedStroke]) {
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.active_dynamic_tiles.contains(&job.tile) {
            return;
        }
        if guard.latest_dynamic_gen.get(&job.tile).copied().unwrap_or(0) > request_gen {
            return;
        }
    }
    let patch_lookup = |hash: super::AssetHash, role: super::PatchAssetRole| {
        let mut store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&hash, role))
    };
    let params = TileComposeParams {
        index: &job.scene,
        tile: job.tile,
        scope_gen: job.scope_gen,
        validated_seq: job.validated_seq,
        elapsed_ms,
        hidden_layers: job.hidden_layers,
        previews,
        live_brush: None,
        live_blend: None,
        patch_assets: Some(&patch_lookup),
        allow_parallel_brush: false,
        cancel: Some(&job.cancel),
    };
    let composed = match compose_world_tile_shared(&params, Some(&ctx.split_cache), &mut |frame| {
        let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&frame.hash))
    }) {
        Ok(c) => c,
        Err(e) => {
            record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "dynamic", job.tile, job.validated_seq, &e);
            return;
        }
    };
    if composed.cancelled || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen || ctx.layers_vis_gen.load(Ordering::Acquire) != job_layers_vis_gen {
        return;
    }
    let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.closed && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen && ctx.layers_vis_gen.load(Ordering::Acquire) == job_layers_vis_gen {
        guard.completed.push_back(CompletedTile {
            tile: job.tile,
            priority: job.priority,
            scope_gen: job.scope_gen,
            validated_seq: job.validated_seq,
            layers_vis_gen: job_layers_vis_gen,
            near_current: false,
            dynamic_sig: Some((dynamic_sig, request_gen)),
            split_warm_only: false,
            rgba8: Arc::new(composed.rgba8),
            pending_assets: composed.pending_assets.len(),
            device_layers: composed.device_layers,
            rendered_objects: composed.rendered_objects,
            from_disk: false,
        });
    }
}

fn run_warm_split_job(ctx: &WorkerCtx, job: &TileJob, job_layers_vis_gen: u64, elapsed_ms: u64, active_layer: u8) {
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.active_warm_tiles.contains(&job.tile) {
            return;
        }
    }
    let patch_lookup = |hash: super::AssetHash, role: super::PatchAssetRole| {
        let mut store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&hash, role))
    };
    let params = TileComposeParams {
        index: &job.scene,
        tile: job.tile,
        scope_gen: job.scope_gen,
        validated_seq: job.validated_seq,
        elapsed_ms,
        hidden_layers: job.hidden_layers,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: Some(&patch_lookup),
        allow_parallel_brush: false,
        cancel: Some(&job.cancel),
    };
    let ok = match warm_dynamic_split_bands(&params, active_layer, &ctx.split_cache, &mut |frame| {
        let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&frame.hash))
    }) {
        Ok(v) => v,
        Err(e) => {
            record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "warm_split", job.tile, job.validated_seq, &e);
            return;
        }
    };
    if ok && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen && ctx.layers_vis_gen.load(Ordering::Acquire) == job_layers_vis_gen {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.closed {
            guard.completed.push_back(CompletedTile {
                tile: job.tile,
                priority: job.priority,
                scope_gen: job.scope_gen,
                validated_seq: job.validated_seq,
                layers_vis_gen: job_layers_vis_gen,
                near_current: false,
                dynamic_sig: None,
                split_warm_only: true,
                rgba8: Arc::new(Vec::new()),
                pending_assets: 0,
                device_layers: 0,
                rendered_objects: 0,
                from_disk: false,
            });
        }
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
            let elapsed = st.last_prune.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(10));
            if st.writes_since_prune >= 32 || elapsed {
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
