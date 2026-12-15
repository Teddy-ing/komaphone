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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum JobPriority {
    LiveSplitWarm(u128),
    ColdCoarse(u128),
    AnimatedMedia(u128),
    VisibleTarget(u128),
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
    pub scope_gen: u64,
    pub validated_seq: u64,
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
    dirty_log: DirtyLog,
    closed: bool,
}

struct ActiveJobGuard {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    key: (TileKey, u64, u8, u64),
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active_jobs.remove(&self.key);
        guard.inflight_cancels.remove(&self.key);
    }
}

struct WorkerCtx {
    state: Arc<(Mutex<SharedState>, Condvar)>,
    scope_gen: Arc<AtomicU64>,
    view_gen: Arc<AtomicU64>,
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
        Self { state, media, patches, disk_dir, disk_max_bytes, prune_state, handles }
    }

    pub(super) fn set_active_tiles(&self, active: BTreeSet<TileKey>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let SharedState { pending, active_tiles, active_jobs, .. } = &mut *guard;
        *active_tiles = active;
        pending.retain(|j| {
            let keep = match j.kind {
                JobKind::Dynamic { .. } | JobKind::WarmSplitBands { .. } => true,
                JobKind::Static => active_tiles.contains(&j.tile) || matches!(j.priority, JobPriority::ColdCoarse(_)),
            };
            if !keep {
                j.cancel.store(true, Ordering::Relaxed);
                active_jobs.remove(&(j.tile, j.validated_seq, KIND_STATIC, 0));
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
        guard.dirty_log.reset();
    }

    pub(super) fn sync_dirty_log(&self, dirty_log: &DirtyLog, rects: Option<&[WorldRect]>) {
        let mut guard = self.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.dirty_log = dirty_log.clone();
        if rects.is_none() {
            guard.cpu_validated_seqs.clear();
        } else {
            let dl = guard.dirty_log.clone();
            guard.cpu_validated_seqs.retain(|tile, seq| dl.is_tile_valid(*tile, *seq));
        }
        let SharedState { pending, active_jobs, inflight_cancels, dirty_log: dl, .. } = &mut *guard;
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
                false
            } else {
                true
            }
        });
        for (&(tile, validated_seq, _, _), cancel) in inflight_cancels.iter() {
            if rects.is_none() || !dl.is_tile_valid(tile, validated_seq) {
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
                let SharedState { pending, active_jobs, latest_static_seq, .. } = &mut *guard;
                pending.retain(|j| {
                    if matches!(j.kind, JobKind::Static) && j.tile == tile && j.validated_seq < new_seq {
                        j.cancel.store(true, Ordering::Relaxed);
                        active_jobs.remove(&(j.tile, j.validated_seq, KIND_STATIC, 0));
                        false
                    } else {
                        true
                    }
                });
                let static_queued = pending.iter().filter(|j| matches!(j.kind, JobKind::Static)).count();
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
                dirty_log: DirtyLog::default(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let _ = (scope_gen, view_gen, compose_errors);
        let patches = Arc::new(Mutex::new(DecodedPatchStore::new(1024 * 1024)));
        Self { state, media, patches, disk_dir, disk_max_bytes, prune_state, handles: Vec::new() }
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
        JobPriority::LiveSplitPrefetch(r) => (4, rev_seq, r),
        JobPriority::Prefetch(r) => (5, rev_seq, r),
    }
}

fn is_static_job_stale(guard: &SharedState, tile: TileKey, seq: u64) -> bool {
    guard.cpu_validated_seqs.get(&tile).is_some_and(|&s| s >= seq)
        || guard.latest_static_seq.get(&tile).is_some_and(|&s| s > seq)
        || !guard.dirty_log.is_tile_valid(tile, seq)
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
        let (job, key) = {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while guard.pending.is_empty() && !guard.closed {
                guard = ctx.state.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if guard.closed {
                return;
            }
            let best_idx = guard.pending.iter().enumerate().min_by_key(|(_, j)| job_pop_key(j)).map(|(i, _)| i);
            let Some(idx) = best_idx else { continue };
            let job = guard.pending.swap_remove(idx);
            let (kind_tag, sig_key) = match &job.kind {
                JobKind::Static => (KIND_STATIC, 0),
                JobKind::Dynamic { dynamic_sig, .. } => (KIND_DYNAMIC, *dynamic_sig),
                JobKind::WarmSplitBands { warm_sig, .. } => (KIND_WARM_SPLIT, *warm_sig),
            };
            let key = (job.tile, job.validated_seq, kind_tag, sig_key);
            guard.inflight_cancels.insert(key, Arc::clone(&job.cancel));
            (job, key)
        };
        let _active_guard = ActiveJobGuard { state: Arc::clone(&ctx.state), key };

        if job.cancel.load(Ordering::Relaxed) || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen {
            continue;
        }
        match &job.kind {
            JobKind::Static => run_static_job(&ctx, &job),
            JobKind::Dynamic { elapsed_ms, dynamic_sig, request_gen, previews } => {
                run_dynamic_job(&ctx, &job, *elapsed_ms, *dynamic_sig, *request_gen, previews);
            }
            JobKind::WarmSplitBands { elapsed_ms, active_layer, .. } => {
                run_warm_split_job(&ctx, &job, *elapsed_ms, *active_layer);
            }
        }
    }
}

fn run_static_job(ctx: &WorkerCtx, job: &TileJob) {
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if is_static_job_stale(&guard, job.tile, job.validated_seq) {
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
        if ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen {
            let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.closed && !is_static_job_stale(&guard, job.tile, job.validated_seq) {
                guard.completed.push_back(CompletedTile {
                    tile: job.tile,
                    scope_gen: job.scope_gen,
                    validated_seq: job.validated_seq,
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
    let composed = match compose_world_tile(&params, None, &mut |frame| {
        let store = ctx.media.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(store.get(&frame.hash))
    }) {
        Ok(c) => c,
        Err(e) => {
            record_compose_error(&ctx.compose_errors, &ctx.last_error_warn, "static", job.tile, job.validated_seq, &e);
            return;
        }
    };
    if composed.cancelled || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen {
        return;
    }
    {
        let guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.closed || is_static_job_stale(&guard, job.tile, job.validated_seq) {
            return;
        }
    }
    if composed.pending_assets.is_empty()
        && let Some(dir) = ctx.disk_dir.as_deref()
    {
        write_disk_tile(dir, &content_hash, &composed.rgba8, ctx.disk_max_bytes, Some(&ctx.prune_state));
    }
    let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.closed && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen && !is_static_job_stale(&guard, job.tile, job.validated_seq) {
        guard.completed.push_back(CompletedTile {
            tile: job.tile,
            scope_gen: job.scope_gen,
            validated_seq: job.validated_seq,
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

fn run_dynamic_job(ctx: &WorkerCtx, job: &TileJob, elapsed_ms: u64, dynamic_sig: u64, request_gen: u64, previews: &[SharedStroke]) {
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
    if composed.cancelled || ctx.scope_gen.load(Ordering::Acquire) != job.scope_gen {
        return;
    }
    let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !guard.closed && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen {
        guard.completed.push_back(CompletedTile {
            tile: job.tile,
            scope_gen: job.scope_gen,
            validated_seq: job.validated_seq,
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

fn run_warm_split_job(ctx: &WorkerCtx, job: &TileJob, elapsed_ms: u64, active_layer: u8) {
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
    if ok && ctx.scope_gen.load(Ordering::Acquire) == job.scope_gen {
        let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.closed {
            guard.completed.push_back(CompletedTile {
                tile: job.tile,
                scope_gen: job.scope_gen,
                validated_seq: job.validated_seq,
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
