//! Bounded CPU tile cache, scope-isolated lazy dirty-rect validation, optional
//! non-authoritative disk tile cache, and cooperative-cancel background worker pool.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{DeviceId, PatchAssetRole, SharedStroke};
use photocraft_scene::spatial::{
    GPU_LAYERS_CONSERVATIVE, GPU_LAYERS_DESKTOP, MAX_TILE_LOD, MAX_VISIBLE_TILES_CONSERVATIVE, MAX_VISIBLE_TILES_DESKTOP, TILE_APRON, TILE_PHYSICAL, TileKey,
    WorldRect, fallback_quads, pixel_ticks, tile_bounds_for_rect, tile_span, viewport_world_rect,
};
use photocraft_scene::{CanvasId, LAYER_COUNT, StrokeId, Viewport};

use super::compose::{
    DecodedPatchAsset, DynamicSplitCache, LiveBlendPreview, LiveColdBase, RgbaFrame, TileComposeParams, TileComposeResult, compose_world_tile,
    compose_world_tile_nonblocking_live, compose_world_tile_shared, compose_world_tile_shared_prefer_cached_anim, decode_patch_asset_png,
    warm_dynamic_split_bands,
};
use super::index::WorldSceneIndex;
use crate::world_brush::RasterizedBrushStroke;
use crate::{EngineError, Result};

const TILE_RGBA_BYTES: usize = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
const MAX_DIRTY_LOG: usize = 256;
const MAX_QUEUED_JOBS: usize = 256;
const MAX_QUEUED_DYNAMIC_JOBS: usize = 64;
const MAX_COARSE_PREFETCH_TILES: usize = 16;

/// Process-wide monotonic scope generation so distinct `WorldTileManager` instances
/// never collide on `scope_gen` when sharing a `WorldGpu` presenter.
static NEXT_SCOPE_GEN: AtomicU64 = AtomicU64::new(1);

fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

/// Reconciled GPU + CPU + Disk capacity budget (Desktop 256-layer vs Safe-GPU 128-layer).
/// Total CPU tile + split + dynamic caches stay within `<= 192 MiB` desktop / `<= 112 MiB` conservative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileBudget {
    pub gpu_layers: u32,
    pub max_visible_tiles: usize,
    pub reserved_fallback_slots: usize,
    pub reserved_dynamic_slots: usize,
    pub max_uploads_per_frame: usize,
    pub staging_ring_bytes: u64,
    pub cpu_cache_bytes: usize,
    pub dynamic_split_bytes: usize,
    pub dynamic_tile_cache_bytes: usize,
    pub decoded_media_bytes: usize,
    pub disk_cache_bytes: u64,
    pub worker_threads: usize,
}

impl TileBudget {
    pub fn desktop() -> Self {
        let cores = available_cores();
        Self {
            gpu_layers: GPU_LAYERS_DESKTOP,
            max_visible_tiles: MAX_VISIBLE_TILES_DESKTOP,
            reserved_fallback_slots: 32,
            reserved_dynamic_slots: 32,
            max_uploads_per_frame: 12,
            staging_ring_bytes: 4 * 1024 * 1024,
            cpu_cache_bytes: 104 * 1024 * 1024,
            dynamic_split_bytes: 64 * 1024 * 1024,
            dynamic_tile_cache_bytes: 16 * 1024 * 1024,
            decoded_media_bytes: 32 * 1024 * 1024,
            disk_cache_bytes: 256 * 1024 * 1024,
            worker_threads: cores.saturating_sub(2).clamp(1, 6),
        }
    }

    pub fn conservative() -> Self {
        let cores = available_cores();
        Self {
            gpu_layers: GPU_LAYERS_CONSERVATIVE,
            max_visible_tiles: MAX_VISIBLE_TILES_CONSERVATIVE,
            reserved_fallback_slots: 16,
            reserved_dynamic_slots: 16,
            max_uploads_per_frame: 6,
            staging_ring_bytes: 2 * 1024 * 1024,
            cpu_cache_bytes: 52 * 1024 * 1024,
            dynamic_split_bytes: 44 * 1024 * 1024,
            dynamic_tile_cache_bytes: 12 * 1024 * 1024,
            decoded_media_bytes: 16 * 1024 * 1024,
            disk_cache_bytes: 128 * 1024 * 1024,
            worker_threads: cores.saturating_sub(2).clamp(1, 4),
        }
    }
}

fn available_cores() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get)
    }
    #[cfg(target_arch = "wasm32")]
    {
        1
    }
}

/// Hard isolation boundary separating accounts, activations, canvases, and live vs review modes.
/// Any change to `ScopeKey` immediately cancels jobs and purges cached tiles.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScopeKey {
    pub activation: u64,
    pub account_hash: [u8; 32],
    pub canvas: CanvasId,
    pub review_end: Option<u64>,
}

impl ScopeKey {
    pub fn new(activation: u64, account_endpoint: &str, profile: &str, device: &str, canvas: CanvasId, review_end: Option<u64>) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(account_endpoint.as_bytes());
        h.update(&[0]);
        h.update(profile.as_bytes());
        h.update(&[0]);
        h.update(device.as_bytes());
        Self { activation, account_hash: *h.finalize().as_bytes(), canvas, review_end }
    }
}

/// Bounded per-scope dirty-rect log (Codex Correction #4).
/// Preserves unaffected tiles across edits in O(1) push time even for giant dirty rects.
#[derive(Clone, Debug)]
pub struct DirtyLog {
    edit_seq: u64,
    full_invalidation_seq: u64,
    rects: VecDeque<(u64, WorldRect)>,
}

impl Default for DirtyLog {
    fn default() -> Self {
        Self { edit_seq: 1, full_invalidation_seq: 1, rects: VecDeque::new() }
    }
}

impl DirtyLog {
    pub fn reset(&mut self) {
        self.edit_seq = self.edit_seq.saturating_add(1);
        self.full_invalidation_seq = self.edit_seq;
        self.rects.clear();
    }

    pub fn current_seq(&self) -> u64 {
        self.edit_seq
    }

    pub fn full_invalidation_seq(&self) -> u64 {
        self.full_invalidation_seq
    }

    pub fn push_rect(&mut self, rect: WorldRect) -> u64 {
        let normalized = WorldRect::new(rect.min_x, rect.min_y, rect.max_x, rect.max_y);
        self.edit_seq = self.edit_seq.saturating_add(1);
        self.rects.push_back((self.edit_seq, normalized));
        while self.rects.len() > MAX_DIRTY_LOG {
            if let Some((evicted_seq, _)) = self.rects.pop_front() {
                self.full_invalidation_seq = self.full_invalidation_seq.max(evicted_seq);
            }
        }
        self.edit_seq
    }

    pub fn invalidate_all(&mut self) -> u64 {
        self.edit_seq = self.edit_seq.saturating_add(1);
        self.full_invalidation_seq = self.edit_seq;
        self.rects.clear();
        self.edit_seq
    }

    /// Return all dirty world rects pushed strictly after `since_seq`, or `None` if `since_seq`
    /// predates `full_invalidation_seq` (requiring full invalidation across all LODs).
    pub fn dirty_rects_since(&self, since_seq: u64) -> Option<Vec<WorldRect>> {
        if since_seq < self.full_invalidation_seq {
            return None;
        }
        Some(self.rects.iter().filter(|(seq, _)| *seq > since_seq).map(|(_, rect)| *rect).collect())
    }

    /// Check whether a cached tile validated at `validated_seq` is still valid for `current_seq()`.
    /// O(new dirty rects) across all LODs and never enumerates offscreen tiles.
    pub fn is_tile_valid(&self, tile: TileKey, validated_seq: u64) -> bool {
        if validated_seq < self.full_invalidation_seq {
            return false;
        }
        if validated_seq >= self.edit_seq {
            return true;
        }
        let phys = tile.physical_rect();
        for &(seq, rect) in &self.rects {
            if seq > validated_seq && rect.intersects(&phys) {
                return false;
            }
        }
        true
    }
}

/// Cached CPU RGBA8 tile (`260×260` premultiplied) with per-tile lazy validity sequence.
#[derive(Clone)]
pub struct CachedCpuTile {
    pub rgba8: Arc<Vec<u8>>,
    pub validated_seq: u64,
    pub pending_assets: usize,
    pub device_layers: usize,
    pub rendered_objects: usize,
}

/// Cached CPU RGBA8 dynamic tile (animated media and/or peer previews) prepared asynchronously
/// off the UI thread, fenced by `validated_seq`, `dynamic_sig`, and monotonic `request_gen`.
#[derive(Clone)]
pub struct CachedDynamicTile {
    pub rgba8: Arc<Vec<u8>>,
    pub validated_seq: u64,
    pub dynamic_sig: u64,
    pub request_gen: u64,
    pub pending_assets: usize,
}

#[derive(Clone, Debug, Default)]
pub struct TileManagerStats {
    pub cpu_cache_tiles: usize,
    pub cpu_cache_bytes: usize,
    pub dynamic_tile_cache_bytes: usize,
    pub dynamic_split_bytes: usize,
    pub pending_jobs: usize,
    pub pending_dynamic_jobs: usize,
    pub disk_hits: u64,
    pub disk_writes: u64,
    pub preserved_tiles_validated: u64,
    pub compose_errors: u64,
}

/// Decoded media frame LRU shared with background tile workers.
struct DecodedMediaStore {
    max_bytes: usize,
    used_bytes: usize,
    entries: BTreeMap<AssetHash, (Arc<RgbaFrame>, usize)>,
    order: VecDeque<AssetHash>,
}

impl DecodedMediaStore {
    fn new(max_bytes: usize) -> Self {
        Self { max_bytes, used_bytes: 0, entries: BTreeMap::new(), order: VecDeque::new() }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    fn get(&self, hash: &AssetHash) -> Option<Arc<RgbaFrame>> {
        self.entries.get(hash).map(|(f, _)| Arc::clone(f))
    }

    fn insert(&mut self, hash: AssetHash, frame: Arc<RgbaFrame>) {
        let bytes = frame.rgba.len();
        if bytes > self.max_bytes {
            return;
        }
        if self.entries.contains_key(&hash) {
            return;
        }
        while self.used_bytes.saturating_add(bytes) > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_b)) = self.entries.remove(&oldest) {
                self.used_bytes = self.used_bytes.saturating_sub(old_b);
            }
        }
        self.entries.insert(hash, (frame, bytes));
        self.order.push_back(hash);
        self.used_bytes = self.used_bytes.saturating_add(bytes);
    }
}

/// Decoded `RasterPatch` blob LRU shared with background tile workers.
#[inline]
fn patch_role_key(role: PatchAssetRole) -> u8 {
    match role {
        PatchAssetRole::Rgba8 => 0,
        PatchAssetRole::Gray8 => 1,
    }
}

struct DecodedPatchStore {
    max_bytes: usize,
    used_bytes: usize,
    entries: BTreeMap<(AssetHash, u8), (DecodedPatchAsset, usize)>,
    order: VecDeque<(AssetHash, u8)>,
}

impl DecodedPatchStore {
    fn new(max_bytes: usize) -> Self {
        Self { max_bytes, used_bytes: 0, entries: BTreeMap::new(), order: VecDeque::new() }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    fn get(&self, hash: &AssetHash, role: PatchAssetRole) -> Option<DecodedPatchAsset> {
        self.entries.get(&(*hash, patch_role_key(role))).map(|(a, _)| a.clone())
    }

    fn insert(&mut self, hash: AssetHash, role: PatchAssetRole, asset: DecodedPatchAsset) {
        let bytes = match &asset {
            DecodedPatchAsset::Rgba(f) => f.rgba.len(),
            DecodedPatchAsset::Gray(f) => f.gray.len(),
        };
        if bytes > self.max_bytes {
            return;
        }
        let key = (hash, patch_role_key(role));
        if self.entries.contains_key(&key) {
            return;
        }
        while self.used_bytes.saturating_add(bytes) > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_b)) = self.entries.remove(&oldest) {
                self.used_bytes = self.used_bytes.saturating_sub(old_b);
            }
        }
        self.entries.insert(key, (asset, bytes));
        self.order.push_back(key);
        self.used_bytes = self.used_bytes.saturating_add(bytes);
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod pool {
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
            let SharedState { pending, active_jobs, dirty_log: dl, .. } = &mut *guard;
            pending.retain(|j| {
                if matches!(j.kind, JobKind::Static) && !dl.is_tile_valid(j.tile, j.validated_seq) {
                    j.cancel.store(true, Ordering::Relaxed);
                    active_jobs.remove(&(j.tile, j.validated_seq, KIND_STATIC, 0));
                    false
                } else {
                    true
                }
            });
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
            let job = {
                let mut guard = ctx.state.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                while guard.pending.is_empty() && !guard.closed {
                    guard = ctx.state.1.wait(guard).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if guard.closed {
                    return;
                }
                let best_idx = guard.pending.iter().enumerate().min_by_key(|(_, j)| job_pop_key(j)).map(|(i, _)| i);
                let Some(idx) = best_idx else { continue };
                guard.pending.swap_remove(idx)
            };
            let (kind_tag, sig_key) = match &job.kind {
                JobKind::Static => (KIND_STATIC, 0),
                JobKind::Dynamic { dynamic_sig, .. } => (KIND_DYNAMIC, *dynamic_sig),
                JobKind::WarmSplitBands { warm_sig, .. } => (KIND_WARM_SPLIT, *warm_sig),
            };
            let _active_guard = ActiveJobGuard { state: Arc::clone(&ctx.state), key: (job.tile, job.validated_seq, kind_tag, sig_key) };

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
            let store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
            let store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
            let store = ctx.patches.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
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
}

/// Manages world-space LOD tiles across scope boundaries, dirty-rect edits,
/// background workers, CPU LRU cache, async dynamic tile cache, dynamic split cache,
/// and optional disk cache.
pub struct WorldTileManager {
    budget: TileBudget,
    scope: Option<ScopeKey>,
    scope_gen: Arc<AtomicU64>,
    view_gen: Arc<AtomicU64>,
    dynamic_req_gen: u64,
    split_warm_gen: u64,
    scene: Option<Arc<WorldSceneIndex>>,
    hidden_layers: u8,
    layers_fp: Option<[u8; 32]>,
    dirty_log: DirtyLog,
    cpu_cache: BTreeMap<TileKey, CachedCpuTile>,
    cpu_lru: VecDeque<TileKey>,
    cpu_bytes: usize,
    dynamic_cache: BTreeMap<TileKey, CachedDynamicTile>,
    dynamic_lru: VecDeque<TileKey>,
    dynamic_bytes: usize,
    /// Bounded handoff of the most recent non-provisional local live-brush RGBA8 per tile,
    /// keyed with the stroke ID that produced it so rapid consecutive strokes paint onto
    /// the just-finished artwork while the static worker finishes off-thread (never double-applying
    /// the same `StrokeId`).
    live_handoff: BTreeMap<TileKey, (StrokeId, u64, Arc<Vec<u8>>)>,
    live_handoff_world_rev: BTreeMap<TileKey, u64>,
    live_handoff_lru: VecDeque<TileKey>,
    active_stroke_tiles: BTreeSet<TileKey>,
    active_local_stroke: Option<StrokeId>,
    active_local_tiles: BTreeSet<TileKey>,
    provisional_live_tiles: BTreeMap<TileKey, (StrokeId, u64)>,
    split_cache: Arc<std::sync::Mutex<DynamicSplitCache>>,
    compose_errors: Arc<AtomicU64>,
    #[cfg(not(target_arch = "wasm32"))]
    pool: pool::WorkerPool,
    #[cfg(target_arch = "wasm32")]
    media_wasm: DecodedMediaStore,
    #[cfg(target_arch = "wasm32")]
    patches_wasm: DecodedPatchStore,
    stats: TileManagerStats,
}

/// One off-thread `DynamicSplitCache` warming request: `(tile, warm_sig, elapsed_ms, split_devices)`,
/// where `split_devices` contains ONLY the exact preview devices intersecting `tile.physical_rect()`.
pub type SplitWarmJob = (TileKey, u64, u64, Arc<[DeviceId]>);

struct FallbackCandidate {
    valid: bool,
    full: bool,
    min_seq: u64,
    lod: u8,
    sources: Vec<(TileKey, Arc<Vec<u8>>)>,
}

impl WorldTileManager {
    pub fn new(budget: TileBudget, disk_cache_dir: Option<std::path::PathBuf>) -> Self {
        let scope_gen = Arc::new(AtomicU64::new(NEXT_SCOPE_GEN.fetch_add(1, Ordering::AcqRel)));
        let view_gen = Arc::new(AtomicU64::new(1));
        let split_cache = Arc::new(std::sync::Mutex::new(DynamicSplitCache::new(budget.dynamic_split_bytes)));
        let compose_errors = Arc::new(AtomicU64::new(0));
        #[cfg(not(target_arch = "wasm32"))]
        let pool = {
            let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(budget.decoded_media_bytes)));
            let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(budget.decoded_media_bytes)));
            pool::WorkerPool::start(pool::WorkerPoolConfig {
                threads: budget.worker_threads,
                scope_gen: Arc::clone(&scope_gen),
                view_gen: Arc::clone(&view_gen),
                media,
                patches,
                split_cache: Arc::clone(&split_cache),
                disk_dir: disk_cache_dir,
                disk_max_bytes: budget.disk_cache_bytes,
                compose_errors: Arc::clone(&compose_errors),
            })
        };
        #[cfg(target_arch = "wasm32")]
        let _ = disk_cache_dir;
        Self {
            budget,
            scope: None,
            scope_gen,
            view_gen,
            dynamic_req_gen: 1,
            split_warm_gen: 0,
            scene: None,
            hidden_layers: 0,
            layers_fp: None,
            dirty_log: DirtyLog::default(),
            cpu_cache: BTreeMap::new(),
            cpu_lru: VecDeque::new(),
            cpu_bytes: 0,
            dynamic_cache: BTreeMap::new(),
            dynamic_lru: VecDeque::new(),
            dynamic_bytes: 0,
            live_handoff: BTreeMap::new(),
            live_handoff_world_rev: BTreeMap::new(),
            live_handoff_lru: VecDeque::new(),
            active_stroke_tiles: BTreeSet::new(),
            active_local_stroke: None,
            active_local_tiles: BTreeSet::new(),
            provisional_live_tiles: BTreeMap::new(),
            split_cache,
            compose_errors,
            #[cfg(not(target_arch = "wasm32"))]
            pool,
            #[cfg(target_arch = "wasm32")]
            media_wasm: DecodedMediaStore::new(budget.decoded_media_bytes),
            #[cfg(target_arch = "wasm32")]
            patches_wasm: DecodedPatchStore::new(budget.decoded_media_bytes),
            stats: TileManagerStats::default(),
        }
    }

    pub fn budget(&self) -> TileBudget {
        self.budget
    }

    pub fn scope_gen(&self) -> u64 {
        self.scope_gen.load(Ordering::Acquire)
    }

    pub fn edit_seq(&self) -> u64 {
        self.dirty_log.current_seq()
    }

    pub fn full_invalidation_seq(&self) -> u64 {
        self.dirty_log.full_invalidation_seq()
    }

    pub fn dirty_rects_since(&self, since_seq: u64) -> Option<Vec<WorldRect>> {
        self.dirty_log.dirty_rects_since(since_seq)
    }

    pub fn set_active_stroke_tiles(&mut self, tiles: BTreeSet<TileKey>) {
        self.active_stroke_tiles = tiles;
    }

    pub fn active_stroke_tiles(&self) -> &BTreeSet<TileKey> {
        &self.active_stroke_tiles
    }

    pub fn is_live_tile_provisional(&self, tile: TileKey) -> bool {
        self.provisional_live_tiles.contains_key(&tile)
    }

    pub fn split_warm_gen(&self) -> u64 {
        self.split_warm_gen
    }

    pub fn scene(&self) -> Option<&Arc<WorldSceneIndex>> {
        self.scene.as_ref()
    }

    pub fn hidden_layers(&self) -> u8 {
        self.hidden_layers
    }

    /// Update the personal local hidden-layers bitmask (bit `L` set = layer `L` hidden).
    /// Immediately invalidates cached tiles when the bitmask changes so toggling the Eye
    /// icon never serves stale pixels.
    pub fn set_hidden_layers(&mut self, hidden_layers: u8) {
        if self.hidden_layers == hidden_layers {
            return;
        }
        self.hidden_layers = hidden_layers;
        self.layers_fp = self.scene.as_ref().map(|s| s.layers_fingerprint(hidden_layers));
        self.dirty_log.invalidate_all();
        self.cpu_cache.clear();
        self.cpu_lru.clear();
        self.cpu_bytes = 0;
        self.dynamic_cache.clear();
        self.dynamic_lru.clear();
        self.dynamic_bytes = 0;
        self.live_handoff.clear();
        self.live_handoff_world_rev.clear();
        self.live_handoff_lru.clear();
        self.provisional_live_tiles.clear();
        #[cfg(not(target_arch = "wasm32"))]
        self.pool.sync_dirty_log(&self.dirty_log, None);
    }

    pub fn stats(&self) -> TileManagerStats {
        #[cfg(not(target_arch = "wasm32"))]
        let (pending_jobs, pending_dynamic_jobs) = (self.pool.pending_count(), self.pool.pending_dynamic_count());
        #[cfg(target_arch = "wasm32")]
        let (pending_jobs, pending_dynamic_jobs) = (0, 0);
        TileManagerStats {
            cpu_cache_tiles: self.cpu_cache.len(),
            cpu_cache_bytes: self.cpu_bytes,
            dynamic_tile_cache_bytes: self.dynamic_bytes,
            dynamic_split_bytes: self.split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).used_bytes(),
            pending_jobs,
            pending_dynamic_jobs,
            disk_hits: self.stats.disk_hits,
            disk_writes: self.stats.disk_writes,
            preserved_tiles_validated: self.stats.preserved_tiles_validated,
            compose_errors: self.compose_errors.load(Ordering::Relaxed),
        }
    }

    /// Hard purge on account, activation, canvas, or live-vs-review mode change (Codex Correction #4).
    pub fn set_scope(&mut self, scope: ScopeKey, scene: Arc<WorldSceneIndex>) {
        if self.scope.as_ref() != Some(&scope) {
            self.purge_scope();
            self.scope = Some(scope);
            self.layers_fp = Some(scene.layers_fingerprint(self.hidden_layers));
            self.scene = Some(scene);
        } else {
            self.update_scene(scene, None);
        }
    }

    /// Immediately cancel all jobs and discard all cached tiles (called on account/canvas/activation switch).
    pub fn purge_scope(&mut self) {
        self.scope_gen.store(NEXT_SCOPE_GEN.fetch_add(1, Ordering::AcqRel), Ordering::Release);
        self.view_gen.fetch_add(1, Ordering::AcqRel);
        self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.cancel_all();
            self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.media_wasm.clear();
            self.patches_wasm.clear();
        }
        self.scope = None;
        self.scene = None;
        self.layers_fp = None;
        self.dirty_log.reset();
        #[cfg(not(target_arch = "wasm32"))]
        self.pool.sync_dirty_log(&self.dirty_log, None);
        self.cpu_cache.clear();
        self.cpu_lru.clear();
        self.cpu_bytes = 0;
        self.dynamic_cache.clear();
        self.dynamic_lru.clear();
        self.dynamic_bytes = 0;
        self.live_handoff.clear();
        self.live_handoff_world_rev.clear();
        self.live_handoff_lru.clear();
        self.active_stroke_tiles.clear();
        self.active_local_stroke = None;
        self.active_local_tiles.clear();
        self.provisional_live_tiles.clear();
        self.split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Update the scene snapshot within the SAME `ScopeKey`.
    /// Passing `Some(dirty_rects)` preserves 100% of unaffected cached tiles unless shared
    /// layer order or layer opacities changed (which forces clean full invalidation).
    /// Passing `None` marks a full content invalidation without changing the scope identity.
    pub fn update_scene(&mut self, scene: Arc<WorldSceneIndex>, dirty_rects: Option<&[WorldRect]>) {
        let new_fp = scene.layers_fingerprint(self.hidden_layers);
        let layers_changed = self.layers_fp.is_some_and(|old| old != new_fp);
        self.layers_fp = Some(new_fp);
        self.scene = Some(Arc::clone(&scene));
        let effective_dirty = if layers_changed { None } else { dirty_rects };
        match effective_dirty {
            Some(rects) => {
                for &rect in rects {
                    self.dirty_log.push_rect(rect);
                }
                self.invalidate_stale_live_handoffs(&scene, rects);
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.sync_dirty_log(&self.dirty_log, Some(rects));
            }
            None => {
                self.dirty_log.invalidate_all();
                self.live_handoff.clear();
                self.live_handoff_world_rev.clear();
                self.live_handoff_lru.clear();
                self.provisional_live_tiles.clear();
                self.split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.sync_dirty_log(&self.dirty_log, None);
            }
        }
    }

    fn invalidate_stale_live_handoffs(&mut self, scene: &WorldSceneIndex, rects: &[WorldRect]) {
        if self.live_handoff.is_empty() || rects.is_empty() {
            return;
        }
        let mut drop_tiles = Vec::new();
        for (&tile, (sid, _, _)) in &self.live_handoff {
            let phys = tile.physical_rect();
            if !rects.iter().any(|r| r.intersects(&phys)) {
                continue;
            }
            let stroke_still_visible = scene.world().strokes.get(sid).is_some_and(|s| s.visible);
            if !stroke_still_visible {
                drop_tiles.push(tile);
                continue;
            }
            let handoff_rev = self.live_handoff_world_rev.get(&tile).copied().unwrap_or(0);
            let query = scene.query_tile(tile);
            let other_changed = query.direct.iter().any(|&obj| {
                let Some(entry) = scene.entry(obj) else { return false };
                entry.changed_rev > handoff_rev && obj != super::index::SceneObject::Stroke(*sid)
            });
            if other_changed {
                drop_tiles.push(tile);
            }
        }
        for tile in drop_tiles {
            self.live_handoff.remove(&tile);
            self.live_handoff_world_rev.remove(&tile);
            if let Some(pos) = self.live_handoff_lru.iter().position(|t| *t == tile) {
                self.live_handoff_lru.remove(pos);
            }
        }
    }

    /// Register a decoded media frame so background tile workers can composite it lock-free.
    pub fn register_media_frame(&mut self, hash: AssetHash, frame: Arc<RgbaFrame>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(hash, frame);
        }
        #[cfg(target_arch = "wasm32")]
        self.media_wasm.insert(hash, frame);
    }

    pub fn has_media_frame(&self, hash: &AssetHash) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(hash).is_some()
        }
        #[cfg(target_arch = "wasm32")]
        self.media_wasm.get(hash).is_some()
    }

    /// Register a decoded `RasterPatch` blob so background tile workers and live composition can
    /// render it lock-free, and invalidate any cached tiles that previously had pending assets.
    pub fn register_patch_asset(&mut self, hash: AssetHash, role: PatchAssetRole, asset: DecodedPatchAsset) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(hash, role, asset);
        }
        #[cfg(target_arch = "wasm32")]
        self.patches_wasm.insert(hash, role, asset);
        self.evict_pending_tiles();
    }

    /// Decode and register a `RasterPatch` PNG blob (`Rgba8` or `Gray8`) in one step.
    pub fn register_patch_png(&mut self, hash: AssetHash, expected_w: u32, expected_h: u32, role: PatchAssetRole, png_bytes: &[u8]) -> Result<()> {
        let decoded = decode_patch_asset_png(png_bytes, expected_w, expected_h, role)?;
        self.register_patch_asset(hash, role, decoded);
        Ok(())
    }

    pub fn has_patch_asset(&self, hash: &AssetHash, role: PatchAssetRole) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(hash, role).is_some()
        }
        #[cfg(target_arch = "wasm32")]
        self.patches_wasm.get(hash, role).is_some()
    }

    /// List all uncached `(hash, byte_len, pixel_w, pixel_h, role)` blobs referenced by visible
    /// raster patches intersecting `rect` (skipping locally hidden or zero-opacity layers).
    pub fn missing_patch_assets_in_rect(&self, rect: WorldRect) -> Vec<(AssetHash, u64, u32, u32, PatchAssetRole)> {
        let Some(scene) = self.scene.as_ref() else {
            return Vec::new();
        };
        let world = scene.world();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for patch_id in scene.query_world_rect_patches(rect) {
            let Some(shared) = world.patches.get(&patch_id) else { continue };
            let layer = shared.patch.layer;
            if usize::from(layer) >= LAYER_COUNT
                || (self.hidden_layers & (1u8 << layer)) != 0
                || world.layers.get(usize::from(layer)).is_none_or(|l| l.opacity <= 0.0)
            {
                continue;
            }
            for (hash, byte_len, role) in shared.patch.typed_assets() {
                if !self.has_patch_asset(&hash, role) && seen.insert((hash, patch_role_key(role))) {
                    out.push((hash, byte_len, shared.patch.pixel_w, shared.patch.pixel_h, role));
                }
            }
        }
        out
    }

    fn evict_pending_tiles(&mut self) {
        let pending_cpu: Vec<TileKey> = self.cpu_cache.iter().filter(|(_, c)| c.pending_assets > 0).map(|(&k, _)| k).collect();
        for key in pending_cpu {
            if self.cpu_cache.remove(&key).is_some() {
                self.cpu_bytes = self.cpu_bytes.saturating_sub(TILE_RGBA_BYTES);
                self.cpu_lru.retain(|t| *t != key);
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.remove_cpu_validated_seq(key);
            }
        }
        let pending_dyn: Vec<TileKey> = self.dynamic_cache.iter().filter(|(_, c)| c.pending_assets > 0).map(|(&k, _)| k).collect();
        for key in pending_dyn {
            if self.dynamic_cache.remove(&key).is_some() {
                self.dynamic_bytes = self.dynamic_bytes.saturating_sub(TILE_RGBA_BYTES);
                self.dynamic_lru.retain(|t| *t != key);
            }
        }
    }

    /// Check whether a tile is valid in the CPU cache, lazily advancing `validated_seq`
    /// if no recent dirty rects intersect it (preserving unaffected tiles across edits!).
    pub fn get_valid_cpu_tile(&mut self, tile: TileKey) -> Option<CachedCpuTile> {
        let cur_seq = self.dirty_log.current_seq();
        let valid = self.cpu_cache.get(&tile).is_some_and(|c| self.dirty_log.is_tile_valid(tile, c.validated_seq));
        if !valid {
            return None;
        }
        if let Some(entry) = self.cpu_cache.get_mut(&tile) {
            if entry.validated_seq < cur_seq {
                entry.validated_seq = cur_seq;
                self.stats.preserved_tiles_validated = self.stats.preserved_tiles_validated.saturating_add(1);
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.set_cpu_validated_seq(tile, cur_seq);
            }
            let out = entry.clone();
            self.touch_lru(tile);
            Some(out)
        } else {
            None
        }
    }

    /// Return any cached tile for `tile` regardless of `validated_seq` (used strictly for
    /// temporary fallback during catch-up step swaps or coarse ancestors).
    pub fn get_any_cpu_tile(&self, tile: TileKey) -> Option<CachedCpuTile> {
        self.cpu_cache.get(&tile).cloned()
    }

    pub fn is_tile_valid_at(&self, tile: TileKey, validated_seq: u64) -> bool {
        self.dirty_log.is_tile_valid(tile, validated_seq)
    }

    fn touch_lru(&mut self, tile: TileKey) {
        if let Some(pos) = self.cpu_lru.iter().position(|t| *t == tile) {
            self.cpu_lru.remove(pos);
        }
        self.cpu_lru.push_back(tile);
    }

    fn insert_cpu_tile(&mut self, tile: TileKey, entry: CachedCpuTile) {
        if TILE_RGBA_BYTES > self.budget.cpu_cache_bytes {
            return;
        }
        if let Some(existing) = self.cpu_cache.get(&tile)
            && entry.validated_seq < existing.validated_seq
        {
            return;
        }
        if let Some((_, handoff_seq, _)) = self.live_handoff.get(&tile)
            && entry.validated_seq > *handoff_seq
        {
            self.live_handoff.remove(&tile);
            self.live_handoff_world_rev.remove(&tile);
            if let Some(pos) = self.live_handoff_lru.iter().position(|t| *t == tile) {
                self.live_handoff_lru.remove(pos);
            }
        }
        let already = self.cpu_cache.contains_key(&tile);
        if !already {
            while self.cpu_bytes.saturating_add(TILE_RGBA_BYTES) > self.budget.cpu_cache_bytes {
                let Some(oldest) = self.cpu_lru.pop_front() else {
                    break;
                };
                if self.cpu_cache.remove(&oldest).is_some() {
                    self.cpu_bytes = self.cpu_bytes.saturating_sub(TILE_RGBA_BYTES);
                    #[cfg(not(target_arch = "wasm32"))]
                    self.pool.remove_cpu_validated_seq(oldest);
                }
            }
            self.cpu_bytes = self.cpu_bytes.saturating_add(TILE_RGBA_BYTES);
        }
        let seq = entry.validated_seq;
        self.cpu_cache.insert(tile, entry);
        #[cfg(not(target_arch = "wasm32"))]
        self.pool.set_cpu_validated_seq(tile, seq);
        #[cfg(target_arch = "wasm32")]
        let _ = seq;
        self.touch_lru(tile);
    }

    /// Read-only check whether `tile` currently has a valid entry in `cpu_cache`.
    pub fn has_valid_cpu_tile(&self, tile: TileKey) -> bool {
        self.cpu_cache.get(&tile).is_some_and(|c| self.dirty_log.is_tile_valid(tile, c.validated_seq))
    }

    /// Record a freshly composed non-provisional local live-brush tile so a rapid follow-up
    /// stroke on the same tile paints onto the just-finished artwork while the static worker
    /// renders the committed tile off-thread.
    pub fn record_live_handoff(&mut self, tile: TileKey, stroke_id: StrokeId, base_seq: u64, rgba8: Arc<Vec<u8>>) {
        if rgba8.len() != TILE_RGBA_BYTES {
            return;
        }
        if self.provisional_live_tiles.get(&tile) == Some(&(stroke_id, base_seq)) {
            return;
        }
        let max_entries = if self.budget.gpu_layers >= GPU_LAYERS_DESKTOP { 128usize } else { 64usize };
        let already = self.live_handoff.contains_key(&tile);
        if !already {
            let mut scanned = 0usize;
            let len = self.live_handoff_lru.len();
            while self.live_handoff.len() >= max_entries && scanned < len {
                let Some(oldest) = self.live_handoff_lru.pop_front() else {
                    break;
                };
                scanned += 1;
                if self.active_stroke_tiles.contains(&oldest) || self.active_local_tiles.contains(&oldest) {
                    self.live_handoff_lru.push_back(oldest);
                    continue;
                }
                self.live_handoff.remove(&oldest);
                self.live_handoff_world_rev.remove(&oldest);
            }
        }
        let world_rev = self.scene.as_ref().map_or(0, |s| s.world().revision);
        self.live_handoff.insert(tile, (stroke_id, base_seq, rgba8));
        self.live_handoff_world_rev.insert(tile, world_rev);
        if let Some(pos) = self.live_handoff_lru.iter().position(|t| *t == tile) {
            self.live_handoff_lru.remove(pos);
        }
        self.live_handoff_lru.push_back(tile);
    }

    fn get_live_handoff_for_next_stroke(&self, tile: TileKey, current_stroke_id: StrokeId) -> Option<(u64, Arc<Vec<u8>>)> {
        let (sid, base_seq, rgba8) = self.live_handoff.get(&tile)?;
        if *sid == current_stroke_id || *base_seq < self.dirty_log.full_invalidation_seq {
            return None;
        }
        Some((*base_seq, Arc::clone(rgba8)))
    }

    fn cpu_cache_has_lod(&self, lod: u8) -> bool {
        let start = TileKey { lod, tx: i128::MIN, ty: i128::MIN };
        let end = TileKey { lod, tx: i128::MAX, ty: i128::MAX };
        self.cpu_cache.range(start..=end).next().is_some()
    }

    fn collect_cpu_fallback_for_lod(&self, tile: TileKey, f_lod: u8, max_quads: usize) -> Option<FallbackCandidate> {
        if !self.cpu_cache_has_lod(f_lod) {
            return None;
        }
        let quads = fallback_quads(tile, f_lod, max_quads);
        if quads.is_empty() {
            return None;
        }
        let mut found = Vec::with_capacity(quads.len());
        let mut all_valid = true;
        let mut min_seq = u64::MAX;
        for (fkey, _, _) in &quads {
            if let Some(cached) = self.cpu_cache.get(fkey)
                && cached.rgba8.len() == TILE_RGBA_BYTES
            {
                if !self.dirty_log.is_tile_valid(*fkey, cached.validated_seq) {
                    all_valid = false;
                }
                min_seq = min_seq.min(cached.validated_seq);
                found.push((*fkey, Arc::clone(&cached.rgba8)));
            }
        }
        if found.is_empty() {
            return None;
        }
        let full = found.len() == quads.len();
        Some(FallbackCandidate { valid: full && all_valid, full, min_seq, lod: f_lod, sources: found })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn collect_disk_fallback_for_lod(&self, tile: TileKey, f_lod: u8, max_quads: usize) -> Option<FallbackCandidate> {
        let (Some(scene), Some(dir)) = (&self.scene, self.pool.disk_dir()) else {
            return None;
        };
        let quads = fallback_quads(tile, f_lod, max_quads);
        if quads.is_empty() {
            return None;
        }
        let mut found = Vec::with_capacity(quads.len());
        for (fkey, _, _) in &quads {
            let query = scene.query_tile(*fkey);
            let hash = scene.tile_content_hash_for_view(*fkey, &query, self.hidden_layers);
            if let Some(rgba8) = pool::read_disk_tile(dir, &hash)
                && rgba8.len() == TILE_RGBA_BYTES
            {
                found.push((*fkey, Arc::new(rgba8)));
            }
        }
        if found.is_empty() {
            return None;
        }
        let full = found.len() == quads.len();
        let seq = self.dirty_log.current_seq();
        Some(FallbackCandidate { valid: full, full, min_seq: seq, lod: f_lod, sources: found })
    }

    fn find_fallback_candidate(&self, tile: TileKey) -> Option<FallbackCandidate> {
        let mut best_sources: Option<FallbackCandidate> = None;
        if !self.cpu_cache.is_empty() {
            for f_lod in (tile.lod + 1)..=MAX_TILE_LOD {
                let Some(cand) = self.collect_cpu_fallback_for_lod(tile, f_lod, 4) else {
                    continue;
                };
                let cand_rank = (cand.valid, cand.full, cand.min_seq);
                let better =
                    best_sources.as_ref().is_none_or(|b| (cand_rank, std::cmp::Reverse(f_lod)) > ((b.valid, b.full, b.min_seq), std::cmp::Reverse(b.lod)));
                if better {
                    let is_valid = cand.valid;
                    best_sources = Some(cand);
                    if is_valid {
                        return best_sources;
                    }
                }
            }
            for (delta, max_q) in [(1u8, 16usize), (2u8, 64usize)] {
                let Some(child_lod) = tile.lod.checked_sub(delta) else {
                    break;
                };
                let Some(cand) = self.collect_cpu_fallback_for_lod(tile, child_lod, max_q) else {
                    continue;
                };
                let take_children = best_sources.as_ref().is_none_or(|b| (cand.valid, cand.full, cand.min_seq) > (b.valid, b.full, b.min_seq));
                if take_children {
                    best_sources = Some(cand);
                    if best_sources.as_ref().is_some_and(|b| b.valid) {
                        return best_sources;
                    }
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if best_sources.is_none()
            && let Some(dir) = self.pool.disk_dir()
            && std::fs::read_dir(dir).ok().is_some_and(|mut entries| entries.next().is_some())
        {
            for f_lod in (tile.lod + 1)..=MAX_TILE_LOD {
                if let Some(cand) = self.collect_disk_fallback_for_lod(tile, f_lod, 4) {
                    return Some(cand);
                }
            }
            for (delta, max_q) in [(1u8, 16usize), (2u8, 64usize)] {
                let Some(child_lod) = tile.lod.checked_sub(delta) else {
                    break;
                };
                if let Some(cand) = self.collect_disk_fallback_for_lod(tile, child_lod, max_q) {
                    return Some(cand);
                }
            }
        }
        best_sources
    }

    /// Synthesize a temporary `260×260` RGBA8 base for `tile` by sampling the freshest cached
    /// coarse ancestor (`lod + 1 ..= MAX_TILE_LOD`) or finer children (`lod - 1 ..= lod - 2`)
    /// across CPU and disk caches.
    /// Prevents live drawing from ever flashing blank white when entering a freshly zoomed tile.
    pub fn synthesize_fallback_rgba8(&self, tile: TileKey) -> Option<Arc<Vec<u8>>> {
        let FallbackCandidate { lod: src_lod, sources, .. } = self.find_fallback_candidate(tile)?;
        let side = TILE_PHYSICAL as usize;
        let pt = pixel_ticks(tile.lod);
        let span = tile_span(tile.lod);
        let apron_ticks = pt.saturating_mul(i128::from(TILE_APRON));
        let ox = tile.tx.saturating_mul(span).saturating_sub(apron_ticks);
        let oy = tile.ty.saturating_mul(span).saturating_sub(apron_ticks);
        let half_pt = pt / 2;
        let src_pt = pixel_ticks(src_lod);
        let src_span = tile_span(src_lod);
        let src_apron = src_pt.saturating_mul(i128::from(TILE_APRON));
        if src_pt <= 0 || src_span <= 0 {
            return None;
        }
        let mut out = vec![255u8; TILE_RGBA_BYTES];
        let mut sampled_any = false;
        let max_idx = i128::from(TILE_PHYSICAL.saturating_sub(1));

        for py in 0..side {
            let wy = oy.saturating_add((py as i128).saturating_mul(pt)).saturating_add(half_pt);
            let fty = wy.div_euclid(src_span);
            let row_off = py * side * 4;
            for px in 0..side {
                let wx = ox.saturating_add((px as i128).saturating_mul(pt)).saturating_add(half_pt);
                let ftx = wx.div_euclid(src_span);
                let key = TileKey { lod: src_lod, tx: ftx, ty: fty };
                let Some((_, src_rgba)) = sources.iter().find(|(k, _)| *k == key) else {
                    continue;
                };
                let f_ox = ftx.saturating_mul(src_span).saturating_sub(src_apron);
                let f_oy = fty.saturating_mul(src_span).saturating_sub(src_apron);
                let sx = wx.saturating_sub(f_ox).div_euclid(src_pt).clamp(0, max_idx) as usize;
                let sy = wy.saturating_sub(f_oy).div_euclid(src_pt).clamp(0, max_idx) as usize;
                let src_off = (sy * side + sx) * 4;
                let dst_off = row_off + px * 4;
                if let (Some(src), Some(dst)) = (src_rgba.get(src_off..src_off + 4), out.get_mut(dst_off..dst_off + 4)) {
                    dst.copy_from_slice(src);
                    sampled_any = true;
                }
            }
        }
        sampled_any.then(|| Arc::new(out))
    }

    fn touch_dynamic_lru(&mut self, tile: TileKey) {
        if let Some(pos) = self.dynamic_lru.iter().position(|t| *t == tile) {
            self.dynamic_lru.remove(pos);
        }
        self.dynamic_lru.push_back(tile);
    }

    fn insert_dynamic_tile(&mut self, tile: TileKey, entry: CachedDynamicTile) {
        if TILE_RGBA_BYTES > self.budget.dynamic_tile_cache_bytes {
            return;
        }
        // Monotonic fencing: never let an older async dynamic result overwrite a newer request_gen
        // that is still valid for the current edit sequence.
        if let Some(existing) = self.dynamic_cache.get(&tile)
            && self.dirty_log.is_tile_valid(tile, existing.validated_seq)
            && entry.request_gen < existing.request_gen
        {
            return;
        }
        let already = self.dynamic_cache.contains_key(&tile);
        if !already {
            while self.dynamic_bytes.saturating_add(TILE_RGBA_BYTES) > self.budget.dynamic_tile_cache_bytes {
                let Some(oldest) = self.dynamic_lru.pop_front() else {
                    break;
                };
                if self.dynamic_cache.remove(&oldest).is_some() {
                    self.dynamic_bytes = self.dynamic_bytes.saturating_sub(TILE_RGBA_BYTES);
                }
            }
            self.dynamic_bytes = self.dynamic_bytes.saturating_add(TILE_RGBA_BYTES);
        }
        self.dynamic_cache.insert(tile, entry);
        self.touch_dynamic_lru(tile);
    }

    /// Look up an exact-signature dynamic tile prepared asynchronously on the worker pool.
    pub fn get_valid_dynamic_tile(&mut self, tile: TileKey, dynamic_sig: u64) -> Option<CachedDynamicTile> {
        let cur_seq = self.dirty_log.current_seq();
        let valid = self.dynamic_cache.get(&tile).is_some_and(|c| c.dynamic_sig == dynamic_sig && self.dirty_log.is_tile_valid(tile, c.validated_seq));
        if !valid {
            return None;
        }
        if let Some(entry) = self.dynamic_cache.get_mut(&tile) {
            if entry.validated_seq < cur_seq {
                entry.validated_seq = cur_seq;
            }
            let out = entry.clone();
            self.touch_dynamic_lru(tile);
            Some(out)
        } else {
            None
        }
    }

    /// Look up the most recent valid-scope, valid-edit_seq dynamic tile for `tile` regardless of
    /// animation frame signature, so the UI can keep showing the last valid presentation while
    /// the next animation tick prepares asynchronously.
    pub fn get_any_valid_dynamic_tile(&mut self, tile: TileKey) -> Option<CachedDynamicTile> {
        let valid = self.dynamic_cache.get(&tile).is_some_and(|c| self.dirty_log.is_tile_valid(tile, c.validated_seq));
        if !valid {
            return None;
        }
        let out = self.dynamic_cache.get(&tile).cloned();
        if out.is_some() {
            self.touch_dynamic_lru(tile);
        }
        out
    }

    /// Record a freshly composed dynamic tile (e.g., from an active local brush stroke) so
    /// subsequent frames can reuse or fall back to it without re-composing.
    pub fn record_dynamic_tile(&mut self, tile: TileKey, dynamic_sig: u64, rgba8: Arc<Vec<u8>>, pending_assets: usize) {
        self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
        let entry = CachedDynamicTile { rgba8, validated_seq: self.dirty_log.current_seq(), dynamic_sig, request_gen: self.dynamic_req_gen, pending_assets };
        self.insert_dynamic_tile(tile, entry);
    }

    /// Schedule bounded asynchronous dynamic tile recomposition (animated media and/or peer
    /// previews) off the UI thread, coalescing superseded frames and cancelling offscreen jobs.
    pub fn schedule_dynamic_tiles(&mut self, active_tiles: BTreeSet<TileKey>, jobs: &[(TileKey, u64, u64)], previews: &[SharedStroke]) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_active_dynamic_tiles(active_tiles);
            if jobs.is_empty() {
                return;
            }
            let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
                return;
            };
            let sg = self.scope_gen.load(Ordering::Acquire);
            let vg = self.view_gen.load(Ordering::Acquire);
            let cur_seq = self.dirty_log.current_seq();
            let shared_previews: Arc<[SharedStroke]> = Arc::from(previews);
            for (rank, &(tile, dynamic_sig, elapsed_ms)) in jobs.iter().enumerate() {
                if self.get_valid_dynamic_tile(tile, dynamic_sig).is_some_and(|c| c.pending_assets == 0) {
                    continue;
                }
                self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
                let rgen = self.dynamic_req_gen;
                self.pool.enqueue(pool::TileJob {
                    priority: pool::JobPriority::AnimatedMedia(rank as u128),
                    tile,
                    scope_gen: sg,
                    view_gen: vg,
                    validated_seq: cur_seq,
                    hidden_layers: self.hidden_layers,
                    scene: Arc::clone(&scene),
                    cancel: Arc::new(AtomicBool::new(false)),
                    kind: pool::JobKind::Dynamic { elapsed_ms, dynamic_sig, request_gen: rgen, previews: Arc::clone(&shared_previews) },
                });
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = active_tiles;
            let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
                return;
            };
            let sg = self.scope_gen.load(Ordering::Acquire);
            let cur_seq = self.dirty_log.current_seq();
            let mut done = 0usize;
            for &(tile, dynamic_sig, elapsed_ms) in jobs {
                if done >= 2 {
                    break;
                }
                if self.get_valid_dynamic_tile(tile, dynamic_sig).is_some_and(|c| c.pending_assets == 0) {
                    continue;
                }
                let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));
                let params = TileComposeParams {
                    index: &scene,
                    tile,
                    scope_gen: sg,
                    validated_seq: cur_seq,
                    elapsed_ms,
                    hidden_layers: self.hidden_layers,
                    previews,
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&patch_lookup),
                    allow_parallel_brush: false,
                    cancel: None,
                };
                match compose_world_tile_shared(&params, Some(&self.split_cache), &mut |frame| Ok(self.media_wasm.get(&frame.hash))) {
                    Ok(composed) => {
                        self.record_dynamic_tile(tile, dynamic_sig, Arc::new(composed.rgba8), composed.pending_assets.len());
                        done += 1;
                    }
                    Err(_) => {
                        self.compose_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Drain completed background static AND dynamic tiles into their respective fenced CPU caches.
    /// Returns newly ready static `(TileKey, CachedCpuTile)`.
    pub fn poll_completed(&mut self) -> Vec<(TileKey, CachedCpuTile)> {
        let mut ready = Vec::new();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let cur_sg = self.scope_gen.load(Ordering::Acquire);
            for done in self.pool.drain_completed() {
                if done.scope_gen != cur_sg {
                    continue;
                }
                if !self.dirty_log.is_tile_valid(done.tile, done.validated_seq) {
                    continue;
                }
                if done.split_warm_only {
                    self.split_warm_gen = self.split_warm_gen.saturating_add(1);
                    continue;
                }
                if let Some((dynamic_sig, request_gen)) = done.dynamic_sig {
                    let cached = CachedDynamicTile {
                        rgba8: done.rgba8,
                        validated_seq: done.validated_seq,
                        dynamic_sig,
                        request_gen,
                        pending_assets: done.pending_assets,
                    };
                    self.insert_dynamic_tile(done.tile, cached);
                    continue;
                }
                if done.from_disk {
                    self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                }
                let cached = CachedCpuTile {
                    rgba8: done.rgba8,
                    validated_seq: done.validated_seq,
                    pending_assets: done.pending_assets,
                    device_layers: done.device_layers,
                    rendered_objects: done.rendered_objects,
                };
                self.insert_cpu_tile(done.tile, cached.clone());
                ready.push((done.tile, cached));
            }
        }
        ready
    }

    /// Schedule missing visible tiles, cold `lod + 2` preview tiles (when no fallback exists),
    /// and a 1-tile pan prefetch ring + coarse zoom-out parents around `view` without blocking the UI thread.
    pub fn schedule_view(&mut self, view: &Viewport, target_lod: u8, visible: &[TileKey], missing_no_fallback: &[TileKey]) {
        self.schedule_view_interactive(view, target_lod, visible, missing_no_fallback, true);
    }

    /// Schedule missing visible tiles and (when `allow_prefetch` is true and visible tiles are
    /// already crisp) warm covering `lod + 1` / `lod + 2` zoom-out parents plus a 1-tile pan ring.
    pub fn schedule_view_interactive(&mut self, view: &Viewport, target_lod: u8, visible: &[TileKey], missing_no_fallback: &[TileKey], allow_prefetch: bool) {
        let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
            return;
        };
        let vg = self.view_gen.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();

        let mut active_set: BTreeSet<TileKey> = visible.iter().copied().collect();

        // Compute coarse zoom-out parents (`lod + 1`, `lod + 2`, bounded) and 1-tile pan prefetch ring.
        let mut prefetch = Vec::new();
        if allow_prefetch && let Ok(rect) = viewport_world_rect(view) {
            let mut coarse_added = 0usize;
            for delta in [1u8, 2u8] {
                let Some(c_lod) = target_lod.checked_add(delta).filter(|&l| l <= MAX_TILE_LOD) else {
                    continue;
                };
                let (cx0, cx1, cy0, cy1) = tile_bounds_for_rect(rect, c_lod);
                let nx = cx1.saturating_sub(cx0).saturating_add(1);
                let ny = cy1.saturating_sub(cy0).saturating_add(1);
                if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > MAX_COARSE_PREFETCH_TILES as i128 {
                    continue;
                }
                for cy in cy0..=cy1 {
                    for cx in cx0..=cx1 {
                        if coarse_added >= MAX_COARSE_PREFETCH_TILES {
                            break;
                        }
                        let k = TileKey { lod: c_lod, tx: cx, ty: cy };
                        if active_set.insert(k) {
                            prefetch.push(k);
                            coarse_added += 1;
                        }
                    }
                }
            }
            let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(rect, target_lod);
            for ty in (ty0 - 1)..=(ty1 + 1) {
                for tx in (tx0 - 1)..=(tx1 + 1) {
                    if tx >= tx0 && tx <= tx1 && ty >= ty0 && ty <= ty1 {
                        continue;
                    }
                    let k = TileKey { lod: target_lod, tx, ty };
                    active_set.insert(k);
                    prefetch.push(k);
                }
            }
        }

        // Compute cold coarse `lod + 2` preview tiles ONLY for visible tiles lacking any valid full fallback.
        let mut cold_coarse = BTreeSet::new();
        if !missing_no_fallback.is_empty() && target_lod.saturating_add(2) <= MAX_TILE_LOD {
            let coarse_lod = target_lod.saturating_add(2);
            for &vis in missing_no_fallback {
                for (ckey, _, _) in photocraft_scene::spatial::fallback_quads(vis, coarse_lod, 4) {
                    if self.get_valid_cpu_tile(ckey).is_none() {
                        cold_coarse.insert(ckey);
                    }
                }
            }
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_active_tiles(active_set);
            let mut missing_visible_count = 0usize;
            for (rank, &ckey) in cold_coarse.iter().enumerate() {
                self.pool.enqueue(pool::TileJob {
                    priority: pool::JobPriority::ColdCoarse(rank as u128),
                    tile: ckey,
                    scope_gen: sg,
                    view_gen: vg,
                    validated_seq: cur_seq,
                    hidden_layers: self.hidden_layers,
                    scene: Arc::clone(&scene),
                    cancel: Arc::new(AtomicBool::new(false)),
                    kind: pool::JobKind::Static,
                });
            }
            for (rank, &tkey) in visible.iter().enumerate() {
                if self.get_valid_cpu_tile(tkey).is_some() {
                    continue;
                }
                missing_visible_count += 1;
                self.pool.enqueue(pool::TileJob {
                    priority: pool::JobPriority::VisibleTarget(rank as u128),
                    tile: tkey,
                    scope_gen: sg,
                    view_gen: vg,
                    validated_seq: cur_seq,
                    hidden_layers: self.hidden_layers,
                    scene: Arc::clone(&scene),
                    cancel: Arc::new(AtomicBool::new(false)),
                    kind: pool::JobKind::Static,
                });
            }
            if missing_visible_count == 0 && allow_prefetch {
                for (rank, &pkey) in prefetch.iter().enumerate() {
                    if self.get_valid_cpu_tile(pkey).is_some() {
                        continue;
                    }
                    self.pool.enqueue(pool::TileJob {
                        priority: pool::JobPriority::Prefetch(rank as u128),
                        tile: pkey,
                        scope_gen: sg,
                        view_gen: vg,
                        validated_seq: cur_seq,
                        hidden_layers: self.hidden_layers,
                        scene: Arc::clone(&scene),
                        cancel: Arc::new(AtomicBool::new(false)),
                        kind: pool::JobKind::Static,
                    });
                }
            }
        }

        #[cfg(target_arch = "wasm32")]
        {
            let _ = (sg, vg, cold_coarse, prefetch, active_set);
            // WASM is single-threaded: rasterize up to 2 missing visible tiles per frame progressively.
            let mut done = 0usize;
            for &tkey in visible {
                if done >= 2 {
                    break;
                }
                if self.get_valid_cpu_tile(tkey).is_some() {
                    continue;
                }
                let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));
                let params = TileComposeParams {
                    index: &scene,
                    tile: tkey,
                    scope_gen: sg,
                    validated_seq: cur_seq,
                    elapsed_ms: 0,
                    hidden_layers: self.hidden_layers,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&patch_lookup),
                    allow_parallel_brush: false,
                    cancel: None,
                };
                match compose_world_tile(&params, None, &mut |frame| Ok(self.media_wasm.get(&frame.hash))) {
                    Ok(composed) => {
                        self.insert_cpu_tile(
                            tkey,
                            CachedCpuTile {
                                rgba8: Arc::new(composed.rgba8),
                                validated_seq: cur_seq,
                                pending_assets: composed.pending_assets.len(),
                                device_layers: composed.device_layers,
                                rendered_objects: composed.rendered_objects,
                            },
                        );
                        done += 1;
                    }
                    Err(_) => {
                        self.compose_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Synchronously compose one static tile (used by deterministic tests and exports),
    /// populating the CPU (and optional disk) cache.
    pub fn render_static_tile_blocking(
        &mut self,
        tile: TileKey,
        elapsed_ms: u64,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<CachedCpuTile> {
        if elapsed_ms == 0
            && let Some(hit) = self.get_valid_cpu_tile(tile)
            && hit.pending_assets == 0
        {
            return Ok(hit);
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();

        #[cfg(not(target_arch = "wasm32"))]
        let query_hash = if elapsed_ms == 0 {
            let query = scene.query_tile(tile);
            let h = scene.tile_content_hash_for_view(tile, &query, self.hidden_layers);
            if let Some(dir) = self.pool.disk_dir()
                && let Some(rgba8) = pool::read_disk_tile(dir, &h)
            {
                self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                let cached = CachedCpuTile { rgba8: Arc::new(rgba8), validated_seq: cur_seq, pending_assets: 0, device_layers: 0, rendered_objects: 0 };
                self.insert_cpu_tile(tile, cached.clone());
                return Ok(cached);
            }
            Some(h)
        } else {
            None
        };

        #[cfg(not(target_arch = "wasm32"))]
        let patch_store = self.pool.patch_store();
        #[cfg(not(target_arch = "wasm32"))]
        let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
        #[cfg(target_arch = "wasm32")]
        let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));

        let params = TileComposeParams {
            index: &scene,
            tile,
            scope_gen: sg,
            validated_seq: cur_seq,
            elapsed_ms,
            hidden_layers: self.hidden_layers,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: true,
            cancel: None,
        };
        let composed = compose_world_tile(&params, None, resolve_media)?;
        #[cfg(not(target_arch = "wasm32"))]
        if composed.pending_assets.is_empty()
            && let (Some(h), Some(dir)) = (query_hash, self.pool.disk_dir())
        {
            pool::write_disk_tile(dir, &h, &composed.rgba8, self.pool.disk_max_bytes(), Some(self.pool.prune_state()));
            self.stats.disk_writes = self.stats.disk_writes.saturating_add(1);
        }
        let cached = CachedCpuTile {
            rgba8: Arc::new(composed.rgba8),
            validated_seq: cur_seq,
            pending_assets: composed.pending_assets.len(),
            device_layers: composed.device_layers,
            rendered_objects: composed.rendered_objects,
        };
        if composed.pending_assets.is_empty() {
            self.insert_cpu_tile(tile, cached.clone());
        }
        Ok(cached)
    }

    /// Compose one dynamic tile (overlapping local/peer preview and/or animated media)
    /// using the bounded `DynamicSplitCache` (Codex Correction #3).
    pub fn render_dynamic_tile(
        &mut self,
        tile: TileKey,
        elapsed_ms: u64,
        previews: &[SharedStroke],
        live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<TileComposeResult> {
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();
        #[cfg(not(target_arch = "wasm32"))]
        let patch_store = self.pool.patch_store();
        #[cfg(not(target_arch = "wasm32"))]
        let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
        #[cfg(target_arch = "wasm32")]
        let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));
        let params = TileComposeParams {
            index: &scene,
            tile,
            scope_gen: sg,
            validated_seq: cur_seq,
            elapsed_ms,
            hidden_layers: self.hidden_layers,
            previews,
            live_brush,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: false,
            cancel: None,
        };
        if live_brush.is_some() {
            compose_world_tile_shared_prefer_cached_anim(&params, Some(&self.split_cache), resolve_media)
        } else {
            compose_world_tile_shared(&params, Some(&self.split_cache), resolve_media)
        }
    }

    /// Schedule bounded off-thread `DynamicSplitCache` warming (`LiveSplitWarm` for currently touched
    /// cold tiles and `LiveSplitPrefetch` for immediate neighbor tiles) for active layer `0`.
    pub fn schedule_split_warm_tiles(&mut self, active_tiles: BTreeSet<TileKey>, urgent: &[SplitWarmJob], prefetch: &[SplitWarmJob]) {
        self.schedule_split_warm_tiles_for_layer(active_tiles, urgent, prefetch, 0);
    }

    /// Schedule bounded off-thread `DynamicSplitCache` warming (Below-L, Layer-L prefix, Above-L)
    /// for a specific `active_layer` (`0..8`).
    pub fn schedule_split_warm_tiles_for_layer(
        &mut self,
        active_tiles: BTreeSet<TileKey>,
        urgent: &[SplitWarmJob],
        prefetch: &[SplitWarmJob],
        active_layer: u8,
    ) {
        let active_layer = active_layer.min((LAYER_COUNT - 1) as u8);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_active_warm_tiles(active_tiles);
            if urgent.is_empty() && prefetch.is_empty() {
                return;
            }
            let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
                return;
            };
            let sg = self.scope_gen.load(Ordering::Acquire);
            let vg = self.view_gen.load(Ordering::Acquire);
            let cur_seq = self.dirty_log.current_seq();
            for (rank, (tile, warm_sig, elapsed_ms, split_devices)) in urgent.iter().enumerate() {
                if split_devices.is_empty() {
                    continue;
                }
                self.pool.enqueue(pool::TileJob {
                    priority: pool::JobPriority::LiveSplitWarm(rank as u128),
                    tile: *tile,
                    scope_gen: sg,
                    view_gen: vg,
                    validated_seq: cur_seq,
                    hidden_layers: self.hidden_layers,
                    scene: Arc::clone(&scene),
                    cancel: Arc::new(AtomicBool::new(false)),
                    kind: pool::JobKind::WarmSplitBands { elapsed_ms: *elapsed_ms, warm_sig: *warm_sig, active_layer },
                });
            }
            for (rank, (tile, warm_sig, elapsed_ms, split_devices)) in prefetch.iter().enumerate() {
                if split_devices.is_empty() {
                    continue;
                }
                self.pool.enqueue(pool::TileJob {
                    priority: pool::JobPriority::LiveSplitPrefetch(rank as u128),
                    tile: *tile,
                    scope_gen: sg,
                    view_gen: vg,
                    validated_seq: cur_seq,
                    hidden_layers: self.hidden_layers,
                    scene: Arc::clone(&scene),
                    cancel: Arc::new(AtomicBool::new(false)),
                    kind: pool::JobKind::WarmSplitBands { elapsed_ms: *elapsed_ms, warm_sig: *warm_sig, active_layer },
                });
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (active_tiles, prefetch);
            let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
                return;
            };
            let sg = self.scope_gen.load(Ordering::Acquire);
            let cur_seq = self.dirty_log.current_seq();
            if let Some((tile, _, elapsed_ms, split_devices)) = urgent.first()
                && !split_devices.is_empty()
            {
                let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));
                let params = TileComposeParams {
                    index: &scene,
                    tile: *tile,
                    scope_gen: sg,
                    validated_seq: cur_seq,
                    elapsed_ms: *elapsed_ms,
                    hidden_layers: self.hidden_layers,
                    previews: &[],
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&patch_lookup),
                    allow_parallel_brush: false,
                    cancel: None,
                };
                if warm_dynamic_split_bands(&params, active_layer, &self.split_cache, &mut |frame| Ok(self.media_wasm.get(&frame.hash))).unwrap_or(false) {
                    self.split_warm_gen = self.split_warm_gen.saturating_add(1);
                }
            }
        }
    }

    /// Compose tiles covered by an active live color-smudge / blender preview using the
    /// 3-band `DynamicSplitCache` (Below-L, Layer-L prefix, Above-L) for 60 fps zero-seam
    /// rendering inside the exact layer stack.
    pub fn render_live_blend_tiles(
        &mut self,
        tiles: &[TileKey],
        elapsed_ms: u64,
        previews: &[SharedStroke],
        live_blend: LiveBlendPreview<'_>,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<Vec<(TileKey, TileComposeResult)>> {
        if tiles.is_empty() {
            return Ok(Vec::new());
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();
        let hidden_layers = self.hidden_layers;

        #[cfg(not(target_arch = "wasm32"))]
        if tiles.len() >= 2 {
            use rayon::prelude::*;
            for &tile in tiles {
                for id in scene.query_world_rect_media(tile.physical_rect()) {
                    if let Some(shared) = scene.world().media.get(&id)
                        && let Ok((_, frame)) = shared.media.frame_at(elapsed_ms)
                        && !self.has_media_frame(&frame.hash)
                        && let Some(decoded) = resolve_media(frame)?
                    {
                        self.register_media_frame(frame.hash, decoded);
                    }
                }
            }
            let media_store = self.pool.media_store();
            let patch_store = self.pool.patch_store();
            let split_cache = &self.split_cache;
            let results: Vec<Result<(TileKey, TileComposeResult)>> = tiles
                .par_iter()
                .map(|&tile| {
                    let patch_lookup =
                        |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
                    let params = TileComposeParams {
                        index: &scene,
                        tile,
                        scope_gen: sg,
                        validated_seq: cur_seq,
                        elapsed_ms,
                        hidden_layers,
                        previews,
                        live_brush: None,
                        live_blend: Some(live_blend),
                        patch_assets: Some(&patch_lookup),
                        allow_parallel_brush: false,
                        cancel: None,
                    };
                    let mut resolver = |mf: &MediaFrame| Ok(media_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&mf.hash));
                    let res = compose_world_tile_shared_prefer_cached_anim(&params, Some(split_cache), &mut resolver)?;
                    Ok((tile, res))
                })
                .collect();
            let mut out = Vec::with_capacity(results.len());
            for r in results {
                out.push(r?);
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(tiles.len());
        for &tile in tiles {
            #[cfg(not(target_arch = "wasm32"))]
            let patch_store = self.pool.patch_store();
            #[cfg(not(target_arch = "wasm32"))]
            let patch_lookup =
                |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
            #[cfg(target_arch = "wasm32")]
            let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));
            let params = TileComposeParams {
                index: &scene,
                tile,
                scope_gen: sg,
                validated_seq: cur_seq,
                elapsed_ms,
                hidden_layers,
                previews,
                live_brush: None,
                live_blend: Some(live_blend),
                patch_assets: Some(&patch_lookup),
                allow_parallel_brush: false,
                cancel: None,
            };
            let res = compose_world_tile_shared_prefer_cached_anim(&params, Some(&self.split_cache), resolve_media)?;
            out.push((tile, res));
        }
        Ok(out)
    }

    /// Non-blocking UI-thread composition for active local live-brush tiles.
    /// Never rasterizes committed static bands on the UI thread: composites pure topmost `SrcOver`
    /// strokes directly onto cached RGBA8 tiles (`~0.1 ms`), uses bit-exact `[f32; 4]` W4 split
    /// bands whenever `DynamicSplitCache` is warm, and returns an immediate non-blocking preview
    /// (`used_cold_split_fallback = true`) when a tile requiring W4 split isolation is cold.
    #[allow(clippy::type_complexity)]
    pub fn render_live_tiles_nonblocking<'a>(
        &mut self,
        items: &[(TileKey, u64, bool, Option<(StrokeId, &'a RasterizedBrushStroke)>)],
        local_stroke_id: StrokeId,
        elapsed_ms: u64,
        previews: &[SharedStroke],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<Vec<(TileKey, TileComposeResult)>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();

        if self.active_local_stroke != Some(local_stroke_id) {
            self.active_local_stroke = Some(local_stroke_id);
            self.active_local_tiles.clear();
        }
        for &(tile, ..) in items {
            self.active_local_tiles.insert(tile);
        }

        // Snapshot each tile's cached committed RGBA8 base before dispatching (touches LRU cleanly).
        // When `tile` does not yet have a valid committed tile for `cur_seq` (e.g., rapid consecutive
        // strokes or drawing right after zoom), check exact disk cache, prior live-stroke handoff,
        // stale cached tile, or resampled ancestor/descendant so we NEVER paint over white unnecessarily.
        let prepared: Vec<(TileKey, Option<Arc<Vec<u8>>>, bool, bool, Option<(StrokeId, &'a RasterizedBrushStroke)>)> = items
            .iter()
            .map(|&(tile, bg_sig, has_anim, live_brush)| self.prepare_live_tile_base(&scene, cur_seq, tile, bg_sig, has_anim, local_stroke_id, live_brush))
            .collect();

        #[cfg(not(target_arch = "wasm32"))]
        if prepared.len() >= 2 {
            use rayon::prelude::*;
            for &(tile, _, _, _, _) in &prepared {
                for id in scene.query_world_rect_media(tile.physical_rect()) {
                    if let Some(shared) = scene.world().media.get(&id)
                        && let Ok((_, frame)) = shared.media.frame_at(elapsed_ms)
                        && !self.has_media_frame(&frame.hash)
                        && let Some(decoded) = resolve_media(frame)?
                    {
                        self.register_media_frame(frame.hash, decoded);
                    }
                }
            }
            let media_store = self.pool.media_store();
            let patch_store = self.pool.patch_store();
            let split_cache = &self.split_cache;
            let hidden_layers = self.hidden_layers;
            let results: Vec<Result<(TileKey, bool, TileComposeResult)>> = prepared
                .par_iter()
                .map(|(tile, base_arc, exact_anim, exact_static, live_brush)| {
                    let patch_lookup =
                        |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
                    let params = TileComposeParams {
                        index: &scene,
                        tile: *tile,
                        scope_gen: sg,
                        validated_seq: cur_seq,
                        elapsed_ms,
                        hidden_layers,
                        previews,
                        live_brush: *live_brush,
                        live_blend: None,
                        patch_assets: Some(&patch_lookup),
                        allow_parallel_brush: false,
                        cancel: None,
                    };
                    let base = LiveColdBase { rgba8: base_arc.as_deref().map(Vec::as_slice), is_exact_anim: *exact_anim, is_exact_static: *exact_static };
                    let mut resolver = |mf: &MediaFrame| Ok(media_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&mf.hash));
                    let res = compose_world_tile_nonblocking_live(&params, local_stroke_id, base, split_cache, &mut resolver)?;
                    Ok((*tile, base_arc.is_none(), res))
                })
                .collect();
            let mut out = Vec::with_capacity(results.len());
            for r in results {
                let (tile, missing_base, res) = r?;
                self.record_live_provisional_state(tile, local_stroke_id, cur_seq, missing_base, &res);
                out.push((tile, res));
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(prepared.len());
        let hidden_layers = self.hidden_layers;
        for (tile, base_arc, exact_anim, exact_static, live_brush) in prepared {
            #[cfg(not(target_arch = "wasm32"))]
            let patch_store = self.pool.patch_store();
            #[cfg(not(target_arch = "wasm32"))]
            let patch_lookup =
                |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
            #[cfg(target_arch = "wasm32")]
            let patch_lookup = |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.get(&hash, role));
            let params = TileComposeParams {
                index: &scene,
                tile,
                scope_gen: sg,
                validated_seq: cur_seq,
                elapsed_ms,
                hidden_layers,
                previews,
                live_brush,
                live_blend: None,
                patch_assets: Some(&patch_lookup),
                allow_parallel_brush: false,
                cancel: None,
            };
            let missing_base = base_arc.is_none();
            let base = LiveColdBase { rgba8: base_arc.as_deref().map(Vec::as_slice), is_exact_anim: exact_anim, is_exact_static: exact_static };
            let res = compose_world_tile_nonblocking_live(&params, local_stroke_id, base, &self.split_cache, resolve_media)?;
            self.record_live_provisional_state(tile, local_stroke_id, cur_seq, missing_base, &res);
            out.push((tile, res));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn prepare_live_tile_base<'a>(
        &mut self,
        scene: &WorldSceneIndex,
        cur_seq: u64,
        tile: TileKey,
        bg_sig: u64,
        has_anim: bool,
        local_stroke_id: StrokeId,
        live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    ) -> (TileKey, Option<Arc<Vec<u8>>>, bool, bool, Option<(StrokeId, &'a RasterizedBrushStroke)>) {
        if has_anim {
            if bg_sig != 0
                && let Some(hit) = self.get_valid_dynamic_tile(tile, bg_sig)
            {
                return (tile, Some(hit.rgba8), true, true, live_brush);
            }
            if let Some(prev) = self.get_any_valid_dynamic_tile(tile) {
                return (tile, Some(prev.rgba8), false, true, live_brush);
            }
            if let Some(cpu) = self.get_valid_cpu_tile(tile) {
                return (tile, Some(cpu.rgba8), false, true, live_brush);
            }
            if let Some(disk_cpu) = self.try_load_exact_disk_tile(scene, cur_seq, tile) {
                return (tile, Some(disk_cpu.rgba8), false, true, live_brush);
            }
            let fallback = self
                .get_live_handoff_for_next_stroke(tile, local_stroke_id)
                .map(|(_, b)| b)
                .or_else(|| self.get_any_cpu_tile(tile).map(|c| c.rgba8))
                .or_else(|| self.synthesize_fallback_rgba8(tile));
            return (tile, fallback, false, false, live_brush);
        }
        if let Some(cpu) = self.get_valid_cpu_tile(tile) {
            return (tile, Some(cpu.rgba8), true, true, live_brush);
        }
        if let Some(disk_cpu) = self.try_load_exact_disk_tile(scene, cur_seq, tile) {
            return (tile, Some(disk_cpu.rgba8), true, true, live_brush);
        }
        let stale_cpu = self.get_any_cpu_tile(tile);
        let cpu_seq = stale_cpu.as_ref().map_or(0, |c| c.validated_seq);
        let fallback = self
            .get_live_handoff_for_next_stroke(tile, local_stroke_id)
            .filter(|(h_seq, _)| *h_seq >= cpu_seq)
            .map(|(_, b)| b)
            .or_else(|| stale_cpu.map(|c| c.rgba8))
            .or_else(|| self.synthesize_fallback_rgba8(tile));
        (tile, fallback, true, false, live_brush)
    }

    fn try_load_exact_disk_tile(&mut self, scene: &WorldSceneIndex, cur_seq: u64, tile: TileKey) -> Option<CachedCpuTile> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.pool.disk_dir() {
            let query = scene.query_tile(tile);
            let h = scene.tile_content_hash_for_view(tile, &query, self.hidden_layers);
            if let Some(rgba8) = pool::read_disk_tile(dir, &h) {
                self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                let cached = CachedCpuTile { rgba8: Arc::new(rgba8), validated_seq: cur_seq, pending_assets: 0, device_layers: 0, rendered_objects: 0 };
                self.insert_cpu_tile(tile, cached.clone());
                return Some(cached);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (scene, cur_seq, tile);
        None
    }

    fn record_live_provisional_state(&mut self, tile: TileKey, local_stroke_id: StrokeId, cur_seq: u64, missing_base: bool, res: &TileComposeResult) {
        if missing_base && res.used_stale_base {
            self.provisional_live_tiles.insert(tile, (local_stroke_id, cur_seq));
        } else if !res.used_stale_base && !res.used_cold_split_fallback {
            self.provisional_live_tiles.remove(&tile);
        }
    }

    /// Compose a batch of dirty dynamic tiles, parallelizing across CPU cores on native
    /// when `items.len() >= 2` while sharing `DynamicSplitCache` safely.
    pub fn render_dynamic_tiles_batch<'a>(
        &mut self,
        items: &[(TileKey, Option<(StrokeId, &'a RasterizedBrushStroke)>)],
        elapsed_ms: u64,
        previews: &[SharedStroke],
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<Vec<(TileKey, TileComposeResult)>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if items.len() == 1 {
            let (tile, live_brush) = items[0];
            let res = self.render_dynamic_tile(tile, elapsed_ms, previews, live_brush, resolve_media)?;
            return Ok(vec![(tile, res)]);
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();

        #[cfg(not(target_arch = "wasm32"))]
        {
            use rayon::prelude::*;
            // Pre-resolve any visible media frames referenced by these tiles into `media_store`
            // so worker threads read decoded frames lock-free without calling `&mut resolve_media`.
            for &(tile, _) in items {
                for id in scene.query_world_rect_media(tile.physical_rect()) {
                    if let Some(shared) = scene.world().media.get(&id)
                        && let Ok((_, frame)) = shared.media.frame_at(elapsed_ms)
                        && !self.has_media_frame(&frame.hash)
                        && let Some(decoded) = resolve_media(frame)?
                    {
                        self.register_media_frame(frame.hash, decoded);
                    }
                }
            }
            let media_store = self.pool.media_store();
            let patch_store = self.pool.patch_store();
            let split_cache = &self.split_cache;
            let hidden_layers = self.hidden_layers;
            let results: Vec<Result<(TileKey, TileComposeResult)>> = items
                .par_iter()
                .map(|&(tile, live_brush)| {
                    let patch_lookup =
                        |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
                    let params = TileComposeParams {
                        index: &scene,
                        tile,
                        scope_gen: sg,
                        validated_seq: cur_seq,
                        elapsed_ms,
                        hidden_layers,
                        previews,
                        live_brush,
                        live_blend: None,
                        patch_assets: Some(&patch_lookup),
                        allow_parallel_brush: false,
                        cancel: None,
                    };
                    let mut resolver = |mf: &MediaFrame| Ok(media_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&mf.hash));
                    let res = if live_brush.is_some() {
                        compose_world_tile_shared_prefer_cached_anim(&params, Some(split_cache), &mut resolver)?
                    } else {
                        compose_world_tile_shared(&params, Some(split_cache), &mut resolver)?
                    };
                    Ok((tile, res))
                })
                .collect();
            let mut out = Vec::with_capacity(results.len());
            for r in results {
                out.push(r?);
            }
            Ok(out)
        }
        #[cfg(target_arch = "wasm32")]
        {
            let mut out = Vec::with_capacity(items.len());
            for &(tile, live_brush) in items {
                let res = self.render_dynamic_tile(tile, elapsed_ms, previews, live_brush, resolve_media)?;
                out.push((tile, res));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_paint::presets;
    use photocraft_scene::shared::{AcceptedOp, Edit, OpId, WorldOp, WorldState};
    use photocraft_scene::{OwnerId, RegionKey, Srgba};

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }
    fn cid() -> CanvasId {
        CanvasId::new(&hex(1)).unwrap()
    }
    fn owner(n: u128) -> OwnerId {
        OwnerId::new(&hex(10 + n)).unwrap()
    }
    fn dev(n: u128) -> DeviceId {
        DeviceId::new(&hex(100 + n)).unwrap()
    }
    fn make_brush_stroke(id: u128, writer: u128, depth: u8, pts: Vec<[f64; 2]>, color: [f32; 4]) -> photocraft_scene::Stroke {
        let all = presets::builtin();
        let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = 24.0;
        b.color = color;
        let sb = crate::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();
        photocraft_scene::Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(writer),
            revision: 0,
            layer: 0,
            anchor: RegionKey { depth, ..Default::default() },
            points: pts,
            width: f64::from(b.size),
            color: Srgba { rgba: b.color },
            erase: false,
            brush: Some(Box::new(sb)),
            samples: None,
        }
    }
    fn append_stroke(world: &mut WorldState, writer: u128, stroke: photocraft_scene::Stroke) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(50_000 + u128::from(rev))).unwrap(),
                    canvas: world.canvas,
                    author: owner(writer),
                    device: dev(writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke },
                },
            })
            .unwrap();
    }

    #[test]
    fn dirty_log_tracks_cross_lod_invalidations_and_since_rects() {
        let mut log = DirtyLog::default();
        assert_eq!(log.current_seq(), 1);
        let tile_d0 = TileKey::new(77, 0, 0).unwrap();
        let tile_coarse = TileKey::new(80, 0, 0).unwrap();
        let tile_far = TileKey::new(77, 50, 50).unwrap();
        let rect = tile_d0.logical_rect();
        // Push inverted rect to ensure normalization works across all LODs.
        let inv_rect = WorldRect { min_x: rect.max_x, min_y: rect.max_y, max_x: rect.min_x, max_y: rect.min_y };
        let seq2 = log.push_rect(inv_rect);
        assert_eq!(seq2, 2);
        assert!(!log.is_tile_valid(tile_d0, 1));
        assert!(!log.is_tile_valid(tile_coarse, 1));
        assert!(log.is_tile_valid(tile_far, 1));
        assert_eq!(log.dirty_rects_since(1).unwrap().len(), 1);
        assert!(log.dirty_rects_since(2).unwrap().is_empty());
        assert!(log.dirty_rects_since(0).is_none());
    }

    #[test]
    fn cpu_tile_insertion_enforces_validated_seq_monotonicity() {
        let mut world = WorldState::new(cid(), owner(0), "Monotonic".into()).unwrap();
        append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
        let tile = TileKey::new(77, 0, 0).unwrap();

        let newer = CachedCpuTile { rgba8: Arc::new(vec![11u8; TILE_RGBA_BYTES]), validated_seq: 5, pending_assets: 0, device_layers: 1, rendered_objects: 1 };
        let older = CachedCpuTile { rgba8: Arc::new(vec![22u8; TILE_RGBA_BYTES]), validated_seq: 3, pending_assets: 0, device_layers: 1, rendered_objects: 1 };
        mgr.insert_cpu_tile(tile, newer);
        mgr.insert_cpu_tile(tile, older);
        let got = mgr.get_any_cpu_tile(tile).unwrap();
        assert_eq!(got.validated_seq, 5);
        assert_eq!(got.rgba8[0], 11);
    }

    #[test]
    fn live_handoff_raises_cap_and_protects_active_stroke_tiles() {
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        let active_tile = TileKey::new(77, -999, -999).unwrap();
        mgr.set_active_stroke_tiles(BTreeSet::from([active_tile]));
        let s0 = StrokeId::new(&hex(1)).unwrap();
        let buf_active = Arc::new(vec![42u8; TILE_RGBA_BYTES]);
        mgr.record_live_handoff(active_tile, s0, 1, Arc::clone(&buf_active));

        // Insert 130 additional tiles (> desktop cap 128).
        for i in 0..130_i128 {
            let t = TileKey::new(77, i, 0).unwrap();
            let sid = StrokeId::new(&hex(10 + i as u128)).unwrap();
            mgr.record_live_handoff(t, sid, 2, Arc::new(vec![99u8; TILE_RGBA_BYTES]));
        }

        let probe_stroke = StrokeId::new(&hex(9999)).unwrap();
        let kept_active = mgr.get_live_handoff_for_next_stroke(active_tile, probe_stroke);
        assert!(kept_active.is_some(), "active_stroke_tiles entry must never be evicted while active");
        assert!(mgr.live_handoff.len() <= 129, "live_handoff should remain bounded around desktop cap 128");
        assert!(mgr.live_handoff.len() >= 128, "live_handoff desktop cap must be raised from 30 to 128");
    }

    #[test]
    fn live_fallback_walks_far_ancestors_descendants_and_marks_uncached_provisional() {
        let mut world = WorldState::new(cid(), owner(0), "Fallback".into()).unwrap();
        append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [80.0, 80.0]], [0.9, 0.1, 0.1, 1.0]));
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), Arc::clone(&idx));

        let fine_tile = TileKey::new(70, 0, 0).unwrap();
        let live_stroke = make_brush_stroke(2, 0, 0, vec![[10.0, 10.0], [30.0, 30.0]], [0.1, 0.1, 0.9, 1.0]);
        let preview = SharedStroke { stroke: live_stroke.clone(), device: dev(0), provenance: None, visible: true, created_revision: 99, changed_revision: 99 };

        // 1. With NO cached ancestor/descendant/exact tile anywhere, non-empty tile must be marked provisional
        //    and MUST NOT record into live_handoff!
        let cold_res =
            mgr.render_live_tiles_nonblocking(&[(fine_tile, 0, false, None)], live_stroke.id, 0, std::slice::from_ref(&preview), &mut |_| Ok(None)).unwrap();
        assert!(cold_res[0].1.used_stale_base);
        assert!(mgr.is_live_tile_provisional(fine_tile));
        mgr.record_live_handoff(fine_tile, live_stroke.id, mgr.edit_seq(), Arc::new(cold_res[0].1.rgba8.clone()));
        assert!(!mgr.live_handoff.contains_key(&fine_tile), "provisional live tile must NOT be recorded into live_handoff");

        // 2. Populate an ancestor 10 LODs up (`lod 80`, beyond old `+6` cap) -> `synthesize_fallback_rgba8` MUST find it!
        let far_ancestor = fallback_quads(fine_tile, 80, 4)[0].0;
        mgr.render_static_tile_blocking(far_ancestor, 0, &mut |_| Ok(None)).unwrap();
        assert!(mgr.synthesize_fallback_rgba8(fine_tile).is_some(), "ancestor > +6 LODs away must synthesize fallback");

        // 3. Also test `lod - 2` descendant fallback when `cpu_cache` has only `lod - 2` children.
        let mut mgr_desc = WorldTileManager::new(TileBudget::conservative(), None);
        mgr_desc.set_scope(ScopeKey::new(2, "https://a.invalid", owner(0).as_str(), dev(0).as_str(), cid(), None), idx);
        let target_parent = TileKey::new(77, 0, 0).unwrap();
        for (child, _, _) in fallback_quads(target_parent, 75, 64) {
            mgr_desc.render_static_tile_blocking(child, 0, &mut |_| Ok(None)).unwrap();
        }
        assert!(mgr_desc.synthesize_fallback_rgba8(target_parent).is_some(), "lod - 2 children must synthesize fallback");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn worker_enqueue_coalesces_duplicate_static_jobs_and_throttles_disk_prune() {
        let tmp = tempfile::tempdir().unwrap();
        let mut world = WorldState::new(cid(), owner(0), "Queue".into()).unwrap();
        append_stroke(&mut world, 0, make_brush_stroke(1, 0, 0, vec![[10.0, 10.0], [50.0, 50.0]], [1.0, 0.0, 0.0, 1.0]));
        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());

        let scope_gen = Arc::new(AtomicU64::new(1));
        let view_gen = Arc::new(AtomicU64::new(1));
        let media = Arc::new(std::sync::Mutex::new(DecodedMediaStore::new(1024 * 1024)));
        let split_cache = Arc::new(std::sync::Mutex::new(DynamicSplitCache::new(1024 * 1024)));
        let compose_errors = Arc::new(AtomicU64::new(0));
        let pool = pool::WorkerPool::paused_for_test(
            Arc::clone(&scope_gen),
            view_gen,
            media,
            split_cache,
            Some(tmp.path().to_path_buf()),
            1024 * 1024,
            Arc::clone(&compose_errors),
        );
        let tile = TileKey::new(77, 0, 0).unwrap();
        let mut dl = DirtyLog::default();
        let seq10 = dl.push_rect(tile.logical_rect());
        let seq11 = dl.push_rect(tile.logical_rect());
        pool.sync_dirty_log(&dl, None);
        pool.set_active_tiles(BTreeSet::from([tile]));

        let make_job = |seq: u64| pool::TileJob {
            priority: pool::JobPriority::VisibleTarget(0),
            tile,
            scope_gen: 1,
            view_gen: 1,
            validated_seq: seq,
            hidden_layers: 0,
            scene: Arc::clone(&idx),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::Static,
        };
        pool.enqueue(make_job(seq10));
        pool.enqueue(make_job(seq11));
        let static_pending = pool.pending_tiles_for_static();
        assert_eq!(static_pending, vec![(tile, seq11)], "older seq must be coalesced/replaced by newer seq for same tile");

        // Verify compose error counter increments cleanly.
        pool.trigger_test_compose_error(&compose_errors, tile, seq11);
        assert_eq!(compose_errors.load(Ordering::Relaxed), 1);

        // Verify disk prune throttling: 10 writes must NOT run directory prunes on every write.
        let before_runs = pool.prune_state().lock().unwrap().prune_runs;
        let dummy = vec![255u8; TILE_RGBA_BYTES];
        for i in 0..10u8 {
            let mut h = [0u8; 32];
            h[0] = i;
            pool::write_disk_tile(tmp.path(), &h, &dummy, 1024 * 1024, Some(pool.prune_state()));
        }
        let after_runs = pool.prune_state().lock().unwrap().prune_runs;
        assert_eq!(after_runs, before_runs, "10 rapid writes (< 32, < 10s) must throttle prune_disk_dir_if_needed");
        assert!(pool.prune_state().lock().unwrap().dirty);
    }
}
