//! Bounded CPU tile cache, scope-isolated lazy dirty-rect validation, optional
//! non-authoritative disk tile cache, and cooperative-cancel background worker pool.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};

use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{DeviceId, PatchAssetRole, SharedStroke};
use photocraft_scene::spatial::{
    GPU_LAYERS_CONSERVATIVE, GPU_LAYERS_DESKTOP, MAX_TILE_LOD, MAX_VISIBLE_TILES_CONSERVATIVE, MAX_VISIBLE_TILES_DESKTOP, TILE_APRON, TILE_PHYSICAL, TileKey,
    WorldRect, fallback_quads, pixel_ticks, tile_bounds_for_rect, tile_span, viewport_world_rect,
};
use photocraft_scene::{CanvasId, LAYER_COUNT, StrokeId, Viewport};

use super::compose::{
    DecodedPatchAsset, DynamicSplitCache, GrayFrame, LiveBlendPreview, LiveColdBase, RgbaFrame, TileComposeParams, TileComposeResult, compose_world_tile,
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
const OVERVIEW_PIN_CAP_DESKTOP: usize = 16;
const OVERVIEW_PIN_CAP_CONSERVATIVE: usize = 6;
const MAX_LIVE_BLEND_HANDOFF_TILES: usize = 64;
const MAX_FAILED_DECODE_HASHES: usize = 512;

/// Process-wide monotonic scope generation so distinct `WorldTileManager` instances
/// never collide on `scope_gen` when sharing a `WorldGpu` presenter.
static NEXT_SCOPE_GEN: AtomicU64 = AtomicU64::new(1);

type PreparedLiveTileItem<'a> = (TileKey, Option<Arc<Vec<u8>>>, bool, bool, Option<(StrokeId, &'a RasterizedBrushStroke)>);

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
    pub decoded_patch_bytes: usize,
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
            decoded_patch_bytes: 128 * 1024 * 1024,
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
            decoded_patch_bytes: 64 * 1024 * 1024,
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

/// Cached CPU RGBA8 tile (`260Ã—260` premultiplied) with per-tile lazy validity sequence.
#[derive(Clone)]
pub struct CachedCpuTile {
    pub rgba8: Arc<Vec<u8>>,
    pub validated_seq: u64,
    pub layers_vis_gen: u64,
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

    fn contains(&self, hash: &AssetHash, role: PatchAssetRole) -> bool {
        self.entries.contains_key(&(*hash, patch_role_key(role)))
    }

    fn touch(&mut self, key: (AssetHash, u8)) {
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
    }

    fn get(&mut self, hash: &AssetHash, role: PatchAssetRole) -> Option<DecodedPatchAsset> {
        let key = (*hash, patch_role_key(role));
        let asset = self.entries.get(&key).map(|(a, _)| a.clone())?;
        self.touch(key);
        Some(asset)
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
            self.touch(key);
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
mod pool;

const MAX_CHAINED_HANDOFF_STROKES: usize = 64;

struct LiveHandoffEntry {
    base_world_rev: u64,
    strokes: BTreeSet<StrokeId>,
    last_stroke: StrokeId,
    seq: u64,
    rgba8: Arc<Vec<u8>>,
    pre_last: Option<(BTreeSet<StrokeId>, u64, Arc<Vec<u8>>)>,
}

/// Manages world-space LOD tiles across scope boundaries, dirty-rect edits,
/// background workers, CPU LRU cache, async dynamic tile cache, dynamic split cache,
/// and optional disk cache.
pub struct WorldTileManager {
    budget: TileBudget,
    scope: Option<ScopeKey>,
    scope_gen: Arc<AtomicU64>,
    view_gen: Arc<AtomicU64>,
    layers_vis_gen: u64,
    patch_assets_gen: u64,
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
    /// tracking chained local `StrokeId`s so rapid consecutive strokes paint onto the just-finished
    /// artwork as non-provisional exact tiles while static workers finish off-thread.
    live_handoff: BTreeMap<TileKey, LiveHandoffEntry>,
    live_handoff_lru: VecDeque<TileKey>,
    live_blend_handoff: BTreeMap<TileKey, (u64, Arc<Vec<u8>>)>,
    overview_tiles: BTreeSet<TileKey>,
    active_stroke_tiles: BTreeSet<TileKey>,
    active_local_stroke: Option<StrokeId>,
    active_local_tiles: BTreeSet<TileKey>,
    provisional_live_tiles: BTreeMap<TileKey, (StrokeId, u64)>,
    failed_decode_hashes: BTreeSet<AssetHash>,
    failed_decode_lru: VecDeque<AssetHash>,
    split_cache: Arc<std::sync::Mutex<DynamicSplitCache>>,
    compose_errors: Arc<AtomicU64>,
    #[cfg(not(target_arch = "wasm32"))]
    pool: pool::WorkerPool,
    #[cfg(target_arch = "wasm32")]
    media_wasm: DecodedMediaStore,
    #[cfg(target_arch = "wasm32")]
    patches_wasm: std::sync::Mutex<DecodedPatchStore>,
    stats: TileManagerStats,
}

/// One off-thread `DynamicSplitCache` warming request: `(tile, warm_sig, elapsed_ms, split_devices)`,
/// where `split_devices` contains ONLY the exact preview devices intersecting `tile.physical_rect()`.
pub type SplitWarmJob = (TileKey, u64, u64, Arc<[DeviceId]>);

struct FallbackCandidate {
    vis_match: bool,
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
            let patches = Arc::new(std::sync::Mutex::new(DecodedPatchStore::new(budget.decoded_patch_bytes)));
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
            layers_vis_gen: 1,
            patch_assets_gen: 1,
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
            live_handoff_lru: VecDeque::new(),
            live_blend_handoff: BTreeMap::new(),
            overview_tiles: BTreeSet::new(),
            active_stroke_tiles: BTreeSet::new(),
            active_local_stroke: None,
            active_local_tiles: BTreeSet::new(),
            provisional_live_tiles: BTreeMap::new(),
            failed_decode_hashes: BTreeSet::new(),
            failed_decode_lru: VecDeque::new(),
            split_cache,
            compose_errors,
            #[cfg(not(target_arch = "wasm32"))]
            pool,
            #[cfg(target_arch = "wasm32")]
            media_wasm: DecodedMediaStore::new(budget.decoded_media_bytes),
            #[cfg(target_arch = "wasm32")]
            patches_wasm: std::sync::Mutex::new(DecodedPatchStore::new(budget.decoded_patch_bytes)),
            stats: TileManagerStats::default(),
        }
    }

    pub fn budget(&self) -> TileBudget {
        self.budget
    }

    pub fn scope_gen(&self) -> u64 {
        self.scope_gen.load(Ordering::Acquire)
    }

    pub fn layers_vis_gen(&self) -> u64 {
        self.layers_vis_gen
    }

    pub fn patch_assets_gen(&self) -> u64 {
        self.patch_assets_gen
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

    pub fn overview_pin_cap(&self) -> usize {
        if self.budget.gpu_layers <= GPU_LAYERS_CONSERVATIVE || self.budget.reserved_fallback_slots < OVERVIEW_PIN_CAP_DESKTOP {
            OVERVIEW_PIN_CAP_CONSERVATIVE
        } else {
            OVERVIEW_PIN_CAP_DESKTOP
        }
    }

    pub fn overview_tiles(&self) -> &BTreeSet<TileKey> {
        &self.overview_tiles
    }

    pub fn is_overview_tile(&self, tile: TileKey) -> bool {
        self.overview_tiles.contains(&tile)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn drain_failed_tiles(&mut self) -> Vec<(TileKey, u64, String)> {
        self.pool.drain_failed_tiles()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn persistent_compose_error(&self, tile: TileKey) -> Option<(u64, String)> {
        self.pool.persistent_compose_error(tile)
    }

    pub fn record_live_blend_handoff(&mut self, tile: TileKey, min_static_seq: u64, rgba8: Arc<Vec<u8>>) {
        if rgba8.len() != TILE_RGBA_BYTES {
            return;
        }
        if !self.live_blend_handoff.contains_key(&tile)
            && self.live_blend_handoff.len() >= MAX_LIVE_BLEND_HANDOFF_TILES
            && let Some(oldest) = self.live_blend_handoff.keys().next().copied()
        {
            self.live_blend_handoff.remove(&oldest);
        }
        self.live_blend_handoff.insert(tile, (min_static_seq, rgba8));
    }

    pub fn get_live_blend_handoff(&self, tile: TileKey) -> Option<&Arc<Vec<u8>>> {
        self.live_blend_handoff.get(&tile).map(|(_, buf)| buf)
    }

    fn compute_overview_tiles(&self, view: &Viewport, target_lod: u8) -> BTreeSet<TileKey> {
        let cpu_slots = self.budget.cpu_cache_bytes / TILE_RGBA_BYTES;
        let cap = self.overview_pin_cap().min(cpu_slots.saturating_sub(1));
        let mut out = BTreeSet::new();
        let Ok(rect) = viewport_world_rect(view) else {
            return out;
        };
        // Pin covering `LOD 97` tiles first (up to `cap`) so 0.50x wide-pan viewports outside
        // `[-2048, +2048]^2` always retain their covering coarsest overview tiles instead of
        // skipping past a hardcoded 2×2 cap.
        let (rx0, rx1, ry0, ry1) = tile_bounds_for_rect(rect, MAX_TILE_LOD);
        let rnx = rx1.saturating_sub(rx0).saturating_add(1);
        let rny = ry1.saturating_sub(ry0).saturating_add(1);
        if MAX_TILE_LOD >= target_lod && rnx > 0 && rny > 0 && rnx.saturating_mul(rny) <= cap as i128 {
            for ty in ry0..=ry1 {
                for tx in rx0..=rx1 {
                    if out.len() >= cap {
                        return out;
                    }
                    out.insert(TileKey { lod: MAX_TILE_LOD, tx, ty });
                }
            }
        }
        // Pin the 4 root `LOD 97` quadrants `(-1..=0, -1..=0)` within `cap`.
        for ty in -1_i128..=0 {
            for tx in -1_i128..=0 {
                if out.len() >= cap {
                    return out;
                }
                out.insert(TileKey { lod: MAX_TILE_LOD, tx, ty });
            }
        }
        // Retain compact coarse overview LODs (`95..=96`) when compact (`<= 4` tiles) so rapid
        // multi-octave zoom-out preserves intermediate overview backdrops without starving `LOD 97`.
        for o_lod in [MAX_TILE_LOD.saturating_sub(2), MAX_TILE_LOD.saturating_sub(1)] {
            if out.len() >= cap {
                break;
            }
            if o_lod < target_lod {
                continue;
            }
            let (x0, x1, y0, y1) = tile_bounds_for_rect(rect, o_lod);
            let nx = x1.saturating_sub(x0).saturating_add(1);
            let ny = y1.saturating_sub(y0).saturating_add(1);
            if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > 4 {
                continue;
            }
            for ty in y0..=y1 {
                for tx in x0..=x1 {
                    if out.len() >= cap {
                        return out;
                    }
                    out.insert(TileKey { lod: o_lod, tx, ty });
                }
            }
        }
        // Pin a compact `±1` neighbor ring around the current viewport's `LOD 97` footprint within `cap`.
        if rnx > 0 && rny > 0 && rnx.saturating_mul(rny) <= cap as i128 {
            for ty in ry0.saturating_sub(1)..=ry1.saturating_add(1) {
                for tx in rx0.saturating_sub(1)..=rx1.saturating_add(1) {
                    if out.len() >= cap {
                        return out;
                    }
                    out.insert(TileKey { lod: MAX_TILE_LOD, tx, ty });
                }
            }
        }
        let deltas: &[u8] = if target_lod.saturating_add(6) <= MAX_TILE_LOD {
            &[6, 4]
        } else if target_lod.saturating_add(4) <= MAX_TILE_LOD {
            &[4, 2]
        } else if target_lod.saturating_add(2) <= MAX_TILE_LOD {
            &[2, 1]
        } else {
            &[1]
        };
        for &delta in deltas {
            if out.len() >= cap {
                break;
            }
            let Some(o_lod) = target_lod.checked_add(delta).filter(|&l| l <= MAX_TILE_LOD) else {
                continue;
            };
            let (x0, x1, y0, y1) = tile_bounds_for_rect(rect, o_lod);
            let nx = x1.saturating_sub(x0).saturating_add(1);
            let ny = y1.saturating_sub(y0).saturating_add(1);
            if nx <= 0 || ny <= 0 || nx.saturating_mul(ny) > cap as i128 {
                continue;
            }
            for ty in y0..=y1 {
                for tx in x0..=x1 {
                    if out.len() >= cap {
                        return out;
                    }
                    out.insert(TileKey { lod: o_lod, tx, ty });
                }
            }
        }
        out
    }

    /// Update the personal local hidden-layers bitmask (bit `L` set = layer `L` hidden).
    /// Bumps `layers_vis_gen`, preserves untouched cached tiles (and keeps stale-`layers_vis_gen`
    /// cached tiles for affected tiles without re-tagging them so the presenter can avoid flashing
    /// bare white while affected tiles re-render), and clears dynamic/handoff/split caches.
    pub fn set_hidden_layers(&mut self, hidden_layers: u8) {
        if self.hidden_layers == hidden_layers {
            return;
        }
        let toggled_mask = self.hidden_layers ^ hidden_layers;
        let prev_vis_gen = self.layers_vis_gen;
        self.hidden_layers = hidden_layers;
        self.layers_vis_gen = self.layers_vis_gen.saturating_add(1);
        let new_vis_gen = self.layers_vis_gen;
        self.layers_fp = self.scene.as_ref().map(|s| s.layers_fingerprint(hidden_layers));

        let scene = self.scene.clone();
        let effective_mask = scene.as_ref().map_or(toggled_mask, |s| {
            let mut m = 0u8;
            for (idx, layer) in s.world().layers.iter().enumerate() {
                if layer.opacity > 0.0 {
                    m |= 1u8 << idx;
                }
            }
            toggled_mask & m
        });
        let prev_dirty = self.dirty_log.clone();
        let targeted_rects = scene.as_ref().and_then(|s| s.layer_mask_dirty_rects(effective_mask, MAX_DIRTY_LOG));
        let mut preserved_tiles = Vec::new();
        match targeted_rects.as_deref() {
            Some(rects) => {
                for &rect in rects {
                    self.dirty_log.push_rect(rect);
                }
                let cur_seq = self.dirty_log.current_seq();
                for (&tile, entry) in &mut self.cpu_cache {
                    if entry.layers_vis_gen == prev_vis_gen
                        && prev_dirty.is_tile_valid(tile, entry.validated_seq)
                        && self.dirty_log.is_tile_valid(tile, entry.validated_seq)
                    {
                        entry.layers_vis_gen = new_vis_gen;
                        entry.validated_seq = cur_seq;
                        preserved_tiles.push(tile);
                    }
                }
            }
            None => {
                let cur_seq = self.dirty_log.invalidate_all();
                if let Some(s) = scene.as_ref() {
                    for (&tile, entry) in &mut self.cpu_cache {
                        if entry.layers_vis_gen == prev_vis_gen
                            && prev_dirty.is_tile_valid(tile, entry.validated_seq)
                            && !s.tile_intersects_layer_mask(tile, effective_mask)
                        {
                            entry.layers_vis_gen = new_vis_gen;
                            entry.validated_seq = cur_seq;
                            preserved_tiles.push(tile);
                        }
                    }
                }
            }
        }
        self.dynamic_cache.clear();
        self.dynamic_lru.clear();
        self.dynamic_bytes = 0;
        self.live_handoff.clear();
        self.live_handoff_lru.clear();
        self.live_blend_handoff.clear();
        self.provisional_live_tiles.clear();
        self.split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_layers_vis_gen(new_vis_gen);
            self.pool.sync_dirty_log(&self.dirty_log, targeted_rects.as_deref());
            let cur_seq = self.dirty_log.current_seq();
            for tile in preserved_tiles {
                self.pool.set_cpu_validated_seq(tile, cur_seq);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = preserved_tiles;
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
    /// Retains decoded content-addressed `media_store` and `patch_store` ONLY when `(activation,
    /// account_hash, canvas)` match identically and only `review_end` toggled (Live <-> Review).
    pub fn set_scope(&mut self, scope: ScopeKey, scene: Arc<WorldSceneIndex>) {
        if self.scope.as_ref() != Some(&scope) {
            let same_canvas_scope = self
                .scope
                .as_ref()
                .is_some_and(|prev| prev.activation == scope.activation && prev.account_hash == scope.account_hash && prev.canvas == scope.canvas);
            self.purge_scope_inner(!same_canvas_scope);
            self.scope = Some(scope);
            self.layers_fp = Some(scene.layers_fingerprint(self.hidden_layers));
            self.scene = Some(scene);
        } else {
            self.update_scene(scene, None);
        }
    }

    /// Immediately cancel all jobs and discard all cached tiles (called on account/canvas/activation switch).
    pub fn purge_scope(&mut self) {
        self.purge_scope_inner(true);
    }

    fn purge_scope_inner(&mut self, clear_asset_stores: bool) {
        self.scope_gen.store(NEXT_SCOPE_GEN.fetch_add(1, Ordering::AcqRel), Ordering::Release);
        self.view_gen.fetch_add(1, Ordering::AcqRel);
        self.layers_vis_gen = self.layers_vis_gen.saturating_add(1);
        self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_layers_vis_gen(self.layers_vis_gen);
            self.pool.cancel_all();
            if clear_asset_stores {
                self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
            }
        }
        #[cfg(target_arch = "wasm32")]
        if clear_asset_stores {
            self.media_wasm.clear();
            self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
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
        self.live_handoff_lru.clear();
        self.live_blend_handoff.clear();
        self.overview_tiles.clear();
        self.active_stroke_tiles.clear();
        self.active_local_stroke = None;
        self.active_local_tiles.clear();
        self.provisional_live_tiles.clear();
        self.failed_decode_hashes.clear();
        self.failed_decode_lru.clear();
        self.split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
    }

    /// Update the scene snapshot within the SAME `ScopeKey`.
    /// Passing `Some(dirty_rects)` preserves 100% of unaffected cached tiles unless shared
    /// layer order or layer opacities changed (which forces clean full invalidation).
    /// Passing `None` marks a full content invalidation without changing the scope identity.
    pub fn update_scene(&mut self, scene: Arc<WorldSceneIndex>, dirty_rects: Option<&[WorldRect]>) {
        let new_fp = scene.layers_fingerprint(self.hidden_layers);
        let layers_changed = self.layers_fp.is_some_and(|old| old != new_fp);
        if layers_changed {
            self.layers_vis_gen = self.layers_vis_gen.saturating_add(1);
            #[cfg(not(target_arch = "wasm32"))]
            self.pool.set_layers_vis_gen(self.layers_vis_gen);
        }
        self.layers_fp = Some(new_fp);
        self.scene = Some(Arc::clone(&scene));
        let effective_dirty = if layers_changed { None } else { dirty_rects };
        match effective_dirty {
            Some(rects) => {
                for &rect in rects {
                    self.dirty_log.push_rect(rect);
                }
                self.invalidate_stale_live_handoffs(&scene, rects);
                self.live_blend_handoff.retain(|tile, _| {
                    let phys = tile.physical_rect();
                    !rects.iter().any(|r| r.intersects(&phys))
                });
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.sync_dirty_log(&self.dirty_log, Some(rects));
            }
            None => {
                self.dirty_log.invalidate_all();
                self.live_handoff.clear();
                self.live_handoff_lru.clear();
                self.live_blend_handoff.clear();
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
        for (&tile, entry) in &self.live_handoff {
            let phys = tile.physical_rect();
            if !rects.iter().any(|r| r.intersects(&phys)) {
                continue;
            }
            if !self.is_handoff_chain_exact(tile, scene, entry.base_world_rev, &entry.strokes) {
                drop_tiles.push(tile);
            }
        }
        for tile in drop_tiles {
            self.live_handoff.remove(&tile);
            if let Some(pos) = self.live_handoff_lru.iter().position(|t| *t == tile) {
                self.live_handoff_lru.remove(pos);
            }
        }
    }

    fn is_handoff_chain_exact(&self, tile: TileKey, scene: &WorldSceneIndex, base_world_rev: u64, strokes: &BTreeSet<StrokeId>) -> bool {
        if strokes.is_empty() {
            return false;
        }
        let world = scene.world();
        if !strokes.iter().all(|sid| world.strokes.get(sid).is_some_and(|s| s.visible)) {
            return false;
        }
        let query = scene.query_tile(tile);
        !query.direct.iter().any(|&obj| {
            let Some(entry) = scene.entry(obj) else { return false };
            entry.changed_rev > base_world_rev && !matches!(obj, super::index::SceneObject::Stroke(sid) if strokes.contains(&sid))
        })
    }

    /// Register a decoded media frame so background tile workers can composite it lock-free,
    /// and invalidate any cached tiles that previously had pending assets.
    pub fn register_media_frame(&mut self, hash: AssetHash, frame: Arc<RgbaFrame>) {
        self.clear_decode_failure(&hash);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(hash, frame);
        }
        #[cfg(target_arch = "wasm32")]
        self.media_wasm.insert(hash, frame);
        self.patch_assets_gen = self.patch_assets_gen.saturating_add(1);
        self.evict_pending_tiles();
    }

    pub fn has_media_frame(&self, hash: &AssetHash) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(hash).is_some()
        }
        #[cfg(target_arch = "wasm32")]
        self.media_wasm.get(hash).is_some()
    }

    /// Return `true` if `hash` previously failed PNG/image decoding in the current scope.
    pub fn is_decode_failed(&self, hash: &AssetHash) -> bool {
        self.failed_decode_hashes.contains(hash)
    }

    /// Quarantine a corrupt media/patch asset hash (bounded FIFO, cleared on `purge_scope`)
    /// and log the decode error once so broken assets never re-decode every frame.
    pub fn record_decode_failure(&mut self, hash: AssetHash, context: &str, detail: &str) {
        if self.failed_decode_hashes.contains(&hash) {
            return;
        }
        while self.failed_decode_hashes.len() >= MAX_FAILED_DECODE_HASHES {
            let Some(oldest) = self.failed_decode_lru.pop_front() else {
                break;
            };
            self.failed_decode_hashes.remove(&oldest);
        }
        self.failed_decode_hashes.insert(hash);
        self.failed_decode_lru.push_back(hash);
        let h = hash.as_str();
        let prefix = h.get(..12).unwrap_or(h);
        eprintln!("komaphone {context} decode failed (hash={prefix}…): {detail}");
    }

    fn clear_decode_failure(&mut self, hash: &AssetHash) {
        if self.failed_decode_hashes.remove(hash) {
            self.failed_decode_lru.retain(|h| h != hash);
        }
    }

    /// Register a decoded `RasterPatch` blob so background tile workers and live composition can
    /// render it lock-free, and invalidate any cached tiles that previously had pending assets.
    pub fn register_patch_asset(&mut self, hash: AssetHash, role: PatchAssetRole, asset: DecodedPatchAsset) {
        self.clear_decode_failure(&hash);
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(hash, role, asset);
        }
        #[cfg(target_arch = "wasm32")]
        self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(hash, role, asset);
        self.patch_assets_gen = self.patch_assets_gen.saturating_add(1);
        self.evict_pending_tiles();
    }

    /// Decode and register a `RasterPatch` PNG blob (`Rgba8` or `Gray8`) in one step.
    pub fn register_patch_png(&mut self, hash: AssetHash, expected_w: u32, expected_h: u32, role: PatchAssetRole, png_bytes: &[u8]) -> Result<()> {
        let decoded = match decode_patch_asset_png(png_bytes, expected_w, expected_h, role) {
            Ok(d) => d,
            Err(e) => {
                self.record_decode_failure(hash, "patch PNG", &e.to_string());
                return Err(e);
            }
        };
        self.register_patch_asset(hash, role, decoded);
        Ok(())
    }

    /// Directly register already-decoded RGBA8 (and optional Gray8 mask) frames for a newly
    /// committed local `RasterPatch`, bypassing redundant UI-thread PNG decode/re-encode.
    pub fn register_decoded_patch_frames(
        &mut self,
        rgba_hash: AssetHash,
        rgba_frame: Arc<RgbaFrame>,
        mask_hash: Option<AssetHash>,
        mask_frame: Option<Arc<GrayFrame>>,
    ) {
        self.register_patch_asset(rgba_hash, PatchAssetRole::Rgba8, DecodedPatchAsset::Rgba(rgba_frame));
        if let (Some(mh), Some(mf)) = (mask_hash, mask_frame) {
            self.register_patch_asset(mh, PatchAssetRole::Gray8, DecodedPatchAsset::Gray(mf));
        }
    }

    pub fn has_patch_asset(&self, hash: &AssetHash, role: PatchAssetRole) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(hash, role)
        }
        #[cfg(target_arch = "wasm32")]
        self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains(hash, role)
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
                if !self.has_patch_asset(&hash, role) && !self.is_decode_failed(&hash) && seen.insert((hash, patch_role_key(role))) {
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
        let valid = self.cpu_cache.get(&tile).is_some_and(|c| c.layers_vis_gen == self.layers_vis_gen && self.dirty_log.is_tile_valid(tile, c.validated_seq));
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
            && (entry.layers_vis_gen < existing.layers_vis_gen
                || (entry.layers_vis_gen == existing.layers_vis_gen && entry.validated_seq < existing.validated_seq))
        {
            return;
        }
        if let Some(handoff) = self.live_handoff.get(&tile)
            && entry.validated_seq > handoff.seq
            && entry.layers_vis_gen == self.layers_vis_gen
            && entry.pending_assets == 0
            && self.dirty_log.is_tile_valid(tile, entry.validated_seq)
        {
            self.live_handoff.remove(&tile);
            if let Some(pos) = self.live_handoff_lru.iter().position(|t| *t == tile) {
                self.live_handoff_lru.remove(pos);
            }
        }
        if let Some((min_seq, _)) = self.live_blend_handoff.get(&tile)
            && entry.validated_seq >= *min_seq
        {
            self.live_blend_handoff.remove(&tile);
        }
        let already = self.cpu_cache.contains_key(&tile);
        if !already {
            while self.cpu_bytes.saturating_add(TILE_RGBA_BYTES) > self.budget.cpu_cache_bytes {
                let evict_pos = self.cpu_lru.iter().position(|t| !self.overview_tiles.contains(t)).or(if self.cpu_lru.is_empty() { None } else { Some(0) });
                let Some(pos) = evict_pos else {
                    break;
                };
                let Some(oldest) = self.cpu_lru.remove(pos) else {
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
        self.cpu_cache.get(&tile).is_some_and(|c| c.layers_vis_gen == self.layers_vis_gen && self.dirty_log.is_tile_valid(tile, c.validated_seq))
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
        let world_rev = self.scene.as_ref().map_or(0, |s| s.world().revision);
        if let Some(existing) = self.live_handoff.get_mut(&tile) {
            if existing.last_stroke == stroke_id {
                existing.seq = base_seq;
                existing.rgba8 = rgba8;
            } else if existing.seq >= self.dirty_log.full_invalidation_seq && existing.strokes.len() < MAX_CHAINED_HANDOFF_STROKES {
                existing.pre_last = Some((existing.strokes.clone(), existing.seq, Arc::clone(&existing.rgba8)));
                existing.strokes.insert(stroke_id);
                existing.last_stroke = stroke_id;
                existing.seq = base_seq;
                existing.rgba8 = rgba8;
            } else {
                *existing = LiveHandoffEntry {
                    base_world_rev: world_rev,
                    strokes: BTreeSet::from([stroke_id]),
                    last_stroke: stroke_id,
                    seq: base_seq,
                    rgba8,
                    pre_last: None,
                };
            }
        } else {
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
            }
            self.live_handoff.insert(
                tile,
                LiveHandoffEntry {
                    base_world_rev: world_rev,
                    strokes: BTreeSet::from([stroke_id]),
                    last_stroke: stroke_id,
                    seq: base_seq,
                    rgba8,
                    pre_last: None,
                },
            );
        }
        if let Some(pos) = self.live_handoff_lru.iter().position(|t| *t == tile) {
            self.live_handoff_lru.remove(pos);
        }
        self.live_handoff_lru.push_back(tile);
    }

    #[cfg(test)]
    fn get_live_handoff_for_next_stroke(&self, tile: TileKey, current_stroke_id: StrokeId) -> Option<(u64, Arc<Vec<u8>>)> {
        let entry = self.live_handoff.get(&tile)?;
        if entry.strokes.contains(&current_stroke_id) || entry.seq < self.dirty_log.full_invalidation_seq {
            return None;
        }
        Some((entry.seq, Arc::clone(&entry.rgba8)))
    }

    fn get_live_handoff_for_stroke(&self, tile: TileKey, current_stroke_id: Option<StrokeId>, scene: &WorldSceneIndex) -> Option<(u64, Arc<Vec<u8>>, bool)> {
        let entry = self.live_handoff.get(&tile)?;
        if entry.seq < self.dirty_log.full_invalidation_seq {
            return None;
        }
        if let Some(sid) = current_stroke_id {
            if entry.last_stroke == sid {
                let (pre_strokes, pre_seq, pre_rgba8) = entry.pre_last.as_ref()?;
                if *pre_seq < self.dirty_log.full_invalidation_seq {
                    return None;
                }
                let exact = self.is_handoff_chain_exact(tile, scene, entry.base_world_rev, pre_strokes);
                return Some((*pre_seq, Arc::clone(pre_rgba8), exact));
            }
            if entry.strokes.contains(&sid) {
                return None;
            }
        }
        let exact = self.is_handoff_chain_exact(tile, scene, entry.base_world_rev, &entry.strokes);
        Some((entry.seq, Arc::clone(&entry.rgba8), exact))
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
        let mut all_vis_match = true;
        let mut min_seq = u64::MAX;
        for (fkey, _, _) in &quads {
            if let Some(cached) = self.cpu_cache.get(fkey)
                && cached.rgba8.len() == TILE_RGBA_BYTES
            {
                if cached.layers_vis_gen != self.layers_vis_gen {
                    all_vis_match = false;
                    all_valid = false;
                } else if !self.dirty_log.is_tile_valid(*fkey, cached.validated_seq) {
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
        Some(FallbackCandidate { vis_match: full && all_vis_match, valid: full && all_valid, full, min_seq, lod: f_lod, sources: found })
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
        Some(FallbackCandidate { vis_match: full, valid: full, full, min_seq: seq, lod: f_lod, sources: found })
    }

    fn find_fallback_candidate(&self, tile: TileKey) -> Option<FallbackCandidate> {
        let mut best_sources: Option<FallbackCandidate> = None;
        if !self.cpu_cache.is_empty() {
            for f_lod in (tile.lod + 1)..=MAX_TILE_LOD {
                let Some(cand) = self.collect_cpu_fallback_for_lod(tile, f_lod, 4) else {
                    continue;
                };
                let cand_rank = (cand.vis_match, cand.valid, cand.full, std::cmp::Reverse(f_lod), cand.min_seq);
                let better = best_sources.as_ref().is_none_or(|b| cand_rank > (b.vis_match, b.valid, b.full, std::cmp::Reverse(b.lod), b.min_seq));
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
                // Never prefer an incomplete child set over a complete coarse ancestor or white cutout.
                if !cand.full {
                    continue;
                }
                let take_children =
                    best_sources.as_ref().is_none_or(|b| (cand.vis_match, cand.valid, cand.full, cand.min_seq) > (b.vis_match, b.valid, b.full, b.min_seq));
                if take_children {
                    best_sources = Some(cand);
                    if best_sources.as_ref().is_some_and(|b| b.valid) {
                        return best_sources;
                    }
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if best_sources.as_ref().is_none_or(|b| !b.full)
            && let Some(dir) = self.pool.disk_dir()
            && std::fs::read_dir(dir).ok().is_some_and(|mut entries| entries.next().is_some())
        {
            for f_lod in (tile.lod + 1)..=MAX_TILE_LOD {
                let Some(cand) = self.collect_disk_fallback_for_lod(tile, f_lod, 4) else {
                    continue;
                };
                let cand_rank = (cand.vis_match, cand.valid, cand.full, std::cmp::Reverse(f_lod), cand.min_seq);
                let better = best_sources.as_ref().is_none_or(|b| cand_rank > (b.vis_match, b.valid, b.full, std::cmp::Reverse(b.lod), b.min_seq));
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
                let Some(cand) = self.collect_disk_fallback_for_lod(tile, child_lod, max_q) else {
                    continue;
                };
                if !cand.full {
                    continue;
                }
                let take_children =
                    best_sources.as_ref().is_none_or(|b| (cand.vis_match, cand.valid, cand.full, cand.min_seq) > (b.vis_match, b.valid, b.full, b.min_seq));
                if take_children {
                    best_sources = Some(cand);
                    if best_sources.as_ref().is_some_and(|b| b.valid) {
                        return best_sources;
                    }
                }
            }
        }
        best_sources
    }

    /// Synthesize a temporary `260Ã—260` RGBA8 base for `tile` by sampling the freshest cached
    /// coarse ancestor (`lod + 1 ..= MAX_TILE_LOD`) or finer children (`lod - 1 ..= lod - 2`)
    /// across CPU and disk caches.
    /// Prevents live drawing from ever flashing blank white when entering a freshly zoomed tile.
    pub fn synthesize_fallback_rgba8(&self, tile: TileKey) -> Option<Arc<Vec<u8>>> {
        let FallbackCandidate { lod: src_lod, sources, .. } = self.find_fallback_candidate(tile)?;
        if sources.is_empty() {
            return None;
        }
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
        let max_coord = f64::from(TILE_PHYSICAL.saturating_sub(1));
        let pt_f = pt as f64;
        let src_pt_f = src_pt as f64;

        for py in 0..side {
            let wy = oy.saturating_add((py as i128).saturating_mul(pt)).saturating_add(half_pt);
            let fty = wy.div_euclid(src_span);
            let row_off = py * side * 4;
            for px in 0..side {
                let wx = ox.saturating_add((px as i128).saturating_mul(pt)).saturating_add(half_pt);
                let ftx = wx.div_euclid(src_span);
                let exact_key = TileKey { lod: src_lod, tx: ftx, ty: fty };
                let chosen = sources
                    .iter()
                    .find(|(k, _)| *k == exact_key)
                    .or_else(|| sources.iter().min_by_key(|(k, _)| k.tx.abs_diff(ftx).saturating_add(k.ty.abs_diff(fty))));
                let Some((src_key, src_rgba)) = chosen else {
                    continue;
                };
                let f_ox = src_key.tx.saturating_mul(src_span).saturating_sub(src_apron);
                let f_oy = src_key.ty.saturating_mul(src_span).saturating_sub(src_apron);
                let fx = (((ox.saturating_sub(f_ox)) as f64 + (px as f64 + 0.5) * pt_f) / src_pt_f - 0.5).clamp(0.0, max_coord);
                let fy = (((oy.saturating_sub(f_oy)) as f64 + (py as f64 + 0.5) * pt_f) / src_pt_f - 0.5).clamp(0.0, max_coord);
                let x0 = fx.floor() as usize;
                let y0 = fy.floor() as usize;
                let x1 = (x0 + 1).min(side - 1);
                let y1 = (y0 + 1).min(side - 1);
                let tx_w = (fx - x0 as f64) as f32;
                let ty_w = (fy - y0 as f64) as f32;
                let w00 = (1.0 - tx_w) * (1.0 - ty_w);
                let w10 = tx_w * (1.0 - ty_w);
                let w01 = (1.0 - tx_w) * ty_w;
                let w11 = tx_w * ty_w;
                let sample = |sx: usize, sy: usize| -> [f32; 4] {
                    let off = (sy * side + sx) * 4;
                    match src_rgba.get(off..off + 4) {
                        Some(p) => [f32::from(p[0]), f32::from(p[1]), f32::from(p[2]), f32::from(p[3])],
                        None => [255.0; 4],
                    }
                };
                let p00 = sample(x0, y0);
                let p10 = sample(x1, y0);
                let p01 = sample(x0, y1);
                let p11 = sample(x1, y1);
                let a = (p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11).round().clamp(0.0, 255.0) as u8;
                let r = ((p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11).round().clamp(0.0, 255.0) as u8).min(a);
                let g = ((p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11).round().clamp(0.0, 255.0) as u8).min(a);
                let b = ((p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11).round().clamp(0.0, 255.0) as u8).min(a);
                let dst_off = row_off + px * 4;
                if let Some(dst) = out.get_mut(dst_off..dst_off + 4) {
                    dst.copy_from_slice(&[r, g, b, a]);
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
                let patch_lookup =
                    |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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
        #[cfg(not(target_arch = "wasm32"))]
        let mut ready = Vec::new();
        #[cfg(target_arch = "wasm32")]
        let ready = Vec::new();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let cur_sg = self.scope_gen.load(Ordering::Acquire);
            for done in self.pool.drain_completed() {
                if !self.pool.should_accept_completed(&done, cur_sg, self.layers_vis_gen, &self.dirty_log) {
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
                let is_exact_current = self.dirty_log.is_tile_valid(done.tile, done.validated_seq);
                let cached = CachedCpuTile {
                    rgba8: done.rgba8,
                    validated_seq: done.validated_seq,
                    layers_vis_gen: done.layers_vis_gen,
                    pending_assets: done.pending_assets,
                    device_layers: done.device_layers,
                    rendered_objects: done.rendered_objects,
                };
                self.insert_cpu_tile(done.tile, cached.clone());
                if is_exact_current {
                    ready.push((done.tile, cached));
                } else if done.near_current
                    && let Some(scene) = self.scene.as_ref().map(Arc::clone)
                {
                    let cur_seq = self.dirty_log.current_seq();
                    if !self.pool.is_tile_compose_exhausted(done.tile, cur_seq) {
                        self.pool.schedule_followup_static_tile(
                            done.tile,
                            done.priority,
                            cur_sg,
                            self.view_gen.load(Ordering::Acquire),
                            cur_seq,
                            self.hidden_layers,
                            scene,
                        );
                    }
                }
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
        self.schedule_view_with_resident(view, target_lod, visible, missing_no_fallback, &BTreeSet::new(), allow_prefetch);
    }

    /// Variant of [`Self::schedule_view_interactive`] aware of tiles that already have a stale
    /// same-LOD slot resident in GPU VRAM, demoting `ColdCoarse` below `VisibleTarget` for them.
    pub fn schedule_view_with_resident(
        &mut self,
        view: &Viewport,
        target_lod: u8,
        visible: &[TileKey],
        missing_no_fallback: &[TileKey],
        stale_same_lod: &BTreeSet<TileKey>,
        allow_prefetch: bool,
    ) {
        let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
            return;
        };
        let vg = self.view_gen.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();

        let overview = self.compute_overview_tiles(view, target_lod);
        self.overview_tiles = overview.clone();
        let mut active_set: BTreeSet<TileKey> = visible.iter().copied().collect();
        active_set.extend(overview.iter().copied());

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

        // Compute coarse `lod + 2` preview tiles ONLY for visible tiles lacking any valid full fallback.
        // Demote to `DeferredCoarse` (below `VisibleTarget`) when every contributing tile already has
        // a stale same-LOD tile resident in CPU or GPU cache so crisp re-renders finish first.
        let mut cold_coarse: BTreeMap<TileKey, bool> = BTreeMap::new();
        if !missing_no_fallback.is_empty() && target_lod.saturating_add(2) <= MAX_TILE_LOD {
            let coarse_lod = target_lod.saturating_add(2);
            for &vis in missing_no_fallback {
                let has_stale_same_lod = stale_same_lod.contains(&vis) || self.cpu_cache.contains_key(&vis);
                for (ckey, _, _) in photocraft_scene::spatial::fallback_quads(vis, coarse_lod, 4) {
                    if self.get_valid_cpu_tile(ckey).is_none() {
                        let urgent = cold_coarse.entry(ckey).or_insert(false);
                        if !has_stale_same_lod {
                            *urgent = true;
                        }
                    }
                }
            }
        }
        for &ckey in cold_coarse.keys() {
            active_set.insert(ckey);
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_active_tiles(active_set);
            let mut missing_visible_count = 0usize;
            for (rank, (&ckey, &is_truly_cold)) in cold_coarse.iter().enumerate() {
                let priority = if is_truly_cold { pool::JobPriority::ColdCoarse(rank as u128) } else { pool::JobPriority::DeferredCoarse(rank as u128) };
                self.pool.enqueue(pool::TileJob {
                    priority,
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
                if self.pool.is_tile_compose_exhausted(tkey, cur_seq) {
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
            // Refresh the pinned coarse overview pyramid asynchronously without gating on
            // `missing_visible_count == 0`, so zoom-out has coarse tiles immediately ready.
            for (rank, &okey) in overview.iter().enumerate() {
                if self.get_valid_cpu_tile(okey).is_some() || self.pool.is_tile_compose_exhausted(okey, cur_seq) {
                    continue;
                }
                self.pool.enqueue(pool::TileJob {
                    priority: pool::JobPriority::Prefetch(rank as u128),
                    tile: okey,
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
                    if self.get_valid_cpu_tile(pkey).is_some() || self.pool.is_tile_compose_exhausted(pkey, cur_seq) {
                        continue;
                    }
                    self.pool.enqueue(pool::TileJob {
                        priority: pool::JobPriority::Prefetch(overview.len().saturating_add(rank) as u128),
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
            let _ = (sg, vg, cold_coarse, overview, prefetch, active_set);
            // WASM is single-threaded: rasterize up to 2 missing visible tiles per frame progressively.
            let mut done = 0usize;
            for &tkey in visible {
                if done >= 2 {
                    break;
                }
                if self.get_valid_cpu_tile(tkey).is_some() {
                    continue;
                }
                let patch_lookup =
                    |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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
                                layers_vis_gen: self.layers_vis_gen,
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
                let cached = CachedCpuTile {
                    rgba8: Arc::new(rgba8),
                    validated_seq: cur_seq,
                    layers_vis_gen: self.layers_vis_gen,
                    pending_assets: 0,
                    device_layers: 0,
                    rendered_objects: 0,
                };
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
        let patch_lookup =
            |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));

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
            layers_vis_gen: self.layers_vis_gen,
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
        let patch_lookup =
            |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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
                let patch_lookup =
                    |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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
            let patch_lookup =
                |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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

    /// Non-blocking UI-thread composition for active live-blend previews: composites onto
    /// cached RGBA8 bases while `DynamicSplitCache` warms off-thread via `WarmSplitBands`.
    pub fn render_live_blend_tiles_nonblocking(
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
        let sentinel_id = StrokeId::new("ffffffffffffffffffffffffffffffff").map_err(|e| err(e.to_string()))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.dirty_log.current_seq();
        let hidden_layers = self.hidden_layers;

        let prepared: Vec<PreparedLiveTileItem<'_>> =
            tiles.iter().map(|&tile| self.prepare_live_tile_base(&scene, cur_seq, tile, 0, false, None, None)).collect();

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
            let results: Vec<Result<(TileKey, TileComposeResult)>> = prepared
                .par_iter()
                .map(|(tile, base_arc, exact_anim, exact_static, _)| {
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
                        live_brush: None,
                        live_blend: Some(live_blend),
                        patch_assets: Some(&patch_lookup),
                        allow_parallel_brush: false,
                        cancel: None,
                    };
                    let base = LiveColdBase { rgba8: base_arc.as_deref().map(Vec::as_slice), is_exact_anim: *exact_anim, is_exact_static: *exact_static };
                    let mut resolver = |mf: &MediaFrame| Ok(media_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&mf.hash));
                    let res = compose_world_tile_nonblocking_live(&params, sentinel_id, base, split_cache, &mut resolver)?;
                    Ok((*tile, res))
                })
                .collect();
            let mut out = Vec::with_capacity(results.len());
            for r in results {
                out.push(r?);
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(prepared.len());
        for (tile, base_arc, exact_anim, exact_static, _) in prepared {
            #[cfg(not(target_arch = "wasm32"))]
            let patch_store = self.pool.patch_store();
            #[cfg(not(target_arch = "wasm32"))]
            let patch_lookup =
                |hash: AssetHash, role: PatchAssetRole| Ok(patch_store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
            #[cfg(target_arch = "wasm32")]
            let patch_lookup =
                |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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
            let base = LiveColdBase { rgba8: base_arc.as_deref().map(Vec::as_slice), is_exact_anim: exact_anim, is_exact_static: exact_static };
            let res = compose_world_tile_nonblocking_live(&params, sentinel_id, base, &self.split_cache, resolve_media)?;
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
        let prepared: Vec<PreparedLiveTileItem<'a>> = items
            .iter()
            .map(|&(tile, bg_sig, has_anim, live_brush)| {
                self.prepare_live_tile_base(&scene, cur_seq, tile, bg_sig, has_anim, Some(local_stroke_id), live_brush)
            })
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
            let patch_lookup =
                |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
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

    #[allow(clippy::too_many_arguments)]
    fn prepare_live_tile_base<'a>(
        &mut self,
        scene: &WorldSceneIndex,
        cur_seq: u64,
        tile: TileKey,
        bg_sig: u64,
        has_anim: bool,
        local_stroke_id: Option<StrokeId>,
        live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    ) -> PreparedLiveTileItem<'a> {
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
            if let Some((_, handoff_rgba8, exact)) = self.get_live_handoff_for_stroke(tile, local_stroke_id, scene) {
                return (tile, Some(handoff_rgba8), false, exact, live_brush);
            }
            let fallback = self.get_any_cpu_tile(tile).map(|c| c.rgba8).or_else(|| self.synthesize_fallback_rgba8(tile));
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
        if let Some((_, handoff_rgba8, exact)) = self.get_live_handoff_for_stroke(tile, local_stroke_id, scene).filter(|(h_seq, _, _)| *h_seq >= cpu_seq) {
            return (tile, Some(handoff_rgba8), true, exact, live_brush);
        }
        if let Some((b_seq, blend_rgba8)) = self.live_blend_handoff.get(&tile)
            && *b_seq >= cpu_seq
        {
            return (tile, Some(Arc::clone(blend_rgba8)), true, false, live_brush);
        }
        let fallback = stale_cpu.map(|c| c.rgba8).or_else(|| self.synthesize_fallback_rgba8(tile));
        (tile, fallback, true, false, live_brush)
    }

    fn try_load_exact_disk_tile(&mut self, scene: &WorldSceneIndex, cur_seq: u64, tile: TileKey) -> Option<CachedCpuTile> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = self.pool.disk_dir() {
            let query = scene.query_tile(tile);
            let h = scene.tile_content_hash_for_view(tile, &query, self.hidden_layers);
            if let Some(rgba8) = pool::read_disk_tile(dir, &h) {
                self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                let cached = CachedCpuTile {
                    rgba8: Arc::new(rgba8),
                    validated_seq: cur_seq,
                    layers_vis_gen: self.layers_vis_gen,
                    pending_assets: 0,
                    device_layers: 0,
                    rendered_objects: 0,
                };
                self.insert_cpu_tile(tile, cached.clone());
                return Some(cached);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (scene, cur_seq, tile);
        None
    }

    fn record_live_provisional_state(&mut self, tile: TileKey, local_stroke_id: StrokeId, cur_seq: u64, missing_base: bool, res: &TileComposeResult) {
        if (missing_base && res.used_stale_base) || (res.used_cold_split_fallback && res.rendered_objects == 0) {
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
        #[cfg(not(target_arch = "wasm32"))]
        {
            use rayon::prelude::*;
            let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
            let sg = self.scope_gen.load(Ordering::Acquire);
            let cur_seq = self.dirty_log.current_seq();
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
mod tests;
