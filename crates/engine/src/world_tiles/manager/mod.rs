//! Bounded per-layer CPU tile cache, scope-isolated per-layer lazy dirty-rect validation,
//! optional non-authoritative `KLTIL01\0` per-layer disk cache, TRL-09-A GPU mip-aware
//! scheduler, isolated live-layer overlay handoffs, and cooperative-cancel worker pool.
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};

use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{Edit, MAX_EVENT_PAGE, OpId, PatchAssetRole, PatchId, PatchKind, RasterPatch, SharedStroke, WorldState};
use photocraft_scene::spatial::{
    MAX_TILE_LOD, MAX_VISIBLE_TILES_CONSERVATIVE, MAX_VISIBLE_TILES_DESKTOP, TILE_APRON, TILE_PHYSICAL, TileKey, WorldRect, fallback_quads, patch_world_rect,
    pixel_ticks, tile_bounds_for_rect, tile_span, viewport_world_rect,
};
use photocraft_scene::{CanvasId, Double, LAYER_COUNT, StrokeId, Viewport, coordinates};

use super::compose::{
    BakedCheckpointStats, BakedCheckpointStore, BakedLayerCheckpoint, CHECKPOINT_MIN_ITEMS, CHECKPOINT_RGBA16_LEN, DecodedPatchAsset, GpuPatchBounds,
    GrayFrame, LayerTileCheckpointCtx, LayerTileComposeParams, LayerTileComposeResult, LiveBlendPreview, PlanItem, RgbaFrame, SlotKind,
    build_single_layer_plan, compose_world_layer_tile_with_checkpoints, composite_fill_patch_onto_layer_rgba8, composite_live_blend_onto_layer_rgba8,
    composite_previews_onto_layer_rgba8, compute_prefix_fingerprint, decode_patch_asset_png, item_max_rev, layer_tile_is_all_aliased,
    max_static_checkpointable_len, patch_tile_bounds_gpu, plan_snapshot_targets, rasterize_summary_to_gpu_rect, tile_physical_origin_ticks,
};
use super::index::{SceneObject, WorldSceneIndex};
use super::{LayerTileKey, SceneDirtyDelta};
use crate::world_brush::{
    GpuStrokePackOutcome, GpuTileBrushStroke, MAX_GPU_LEGACY_CAPSULE_WIDTH, MAX_GPU_RECT_UPLOAD_BYTES, RasterizedBrushStroke, pack_world_stroke_for_gpu_tile,
};
use crate::{EngineError, Result};

const TILE_RGBA_BYTES: usize = (TILE_PHYSICAL * TILE_PHYSICAL * 4) as usize;
const MAX_DIRTY_LOG: usize = 256;
#[cfg(not(target_arch = "wasm32"))]
const MAX_QUEUED_JOBS: usize = 1024;
#[cfg(not(target_arch = "wasm32"))]
const MAX_QUEUED_DYNAMIC_JOBS: usize = 64;
const MAX_COARSE_PREFETCH_TILES: usize = 16;
const OVERVIEW_TILE_CAP_DESKTOP: usize = 16;
const OVERVIEW_TILE_CAP_CONSERVATIVE: usize = 6;
const OVERVIEW_PIN_CAP_DESKTOP: usize = 128;
const OVERVIEW_PIN_CAP_CONSERVATIVE: usize = 12;
const MAX_EMPTY_META_ENTRIES: usize = 4096;
const MAX_TILE_CONTENT_MEMO_ENTRIES: usize = 8192;
const MAX_LIVE_BLEND_HANDOFF_TILES: usize = 64;
const MAX_FAILED_DECODE_HASHES: usize = 512;
const MAX_CHAINED_HANDOFF_STROKES: usize = 64;
/// Maximum coarse ancestor octave delta searched on CPU for live-brush fallback synthesis (`EW24-03`).
const MAX_CPU_FALLBACK_LOD_DELTA: u8 = 4;
/// Bounded per-stroke provisional fallback base cache capacity (`EW24-03`).
const MAX_LIVE_FALLBACK_BASE_CACHE: usize = 64;

/// Process-wide monotonic scope generation so distinct `WorldTileManager` instances
/// never collide on `scope_gen` when sharing a `WorldGpu` presenter.
static NEXT_SCOPE_GEN: AtomicU64 = AtomicU64::new(1);

struct PreparedLiveLayerItem<'a> {
    tile: TileKey,
    base_rgba: Option<Arc<Vec<u8>>>,
    exact_static: bool,
    coarse_fallback: bool,
    live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
}

fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

/// Reconciled GPU + CPU + Disk capacity budget (Desktop vs Conservative / Safe-GPU).
/// Total CPU tile + dynamic + handoff caches stay within `<= 288 MiB` desktop / `<= 116 MiB` conservative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileBudget {
    pub gpu_layers: u32,
    pub max_visible_tiles: usize,
    pub reserved_fallback_slots: usize,
    pub reserved_dynamic_slots: usize,
    pub max_uploads_per_frame: usize,
    pub staging_ring_bytes: u64,
    pub cpu_cache_bytes: usize,
    pub checkpoint_cache_bytes: usize,
    pub dynamic_tile_cache_bytes: usize,
    pub live_handoff_bytes: usize,
    pub decoded_media_bytes: usize,
    pub decoded_patch_bytes: usize,
    pub disk_cache_bytes: u64,
    pub worker_threads: usize,
}

impl TileBudget {
    pub fn desktop() -> Self {
        let cores = available_cores();
        Self {
            gpu_layers: 1024,
            max_visible_tiles: MAX_VISIBLE_TILES_DESKTOP,
            reserved_fallback_slots: 128,
            reserved_dynamic_slots: 48,
            max_uploads_per_frame: 32,
            staging_ring_bytes: 12 * 1024 * 1024,
            cpu_cache_bytes: 256 * 1024 * 1024,
            checkpoint_cache_bytes: 48 * 1024 * 1024,
            dynamic_tile_cache_bytes: 16 * 1024 * 1024,
            live_handoff_bytes: 16 * 1024 * 1024,
            decoded_media_bytes: 32 * 1024 * 1024,
            decoded_patch_bytes: 128 * 1024 * 1024,
            disk_cache_bytes: 256 * 1024 * 1024,
            worker_threads: cores.saturating_sub(2).clamp(1, 6),
        }
    }

    pub fn conservative() -> Self {
        let cores = available_cores();
        Self {
            gpu_layers: 256,
            max_visible_tiles: MAX_VISIBLE_TILES_CONSERVATIVE,
            reserved_fallback_slots: 24,
            reserved_dynamic_slots: 24,
            max_uploads_per_frame: 12,
            staging_ring_bytes: 4 * 1024 * 1024,
            cpu_cache_bytes: 96 * 1024 * 1024,
            checkpoint_cache_bytes: 16 * 1024 * 1024,
            dynamic_tile_cache_bytes: 12 * 1024 * 1024,
            live_handoff_bytes: 8 * 1024 * 1024,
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

/// Bounded per-layer dirty-rect log.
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

/// Cached isolated CPU RGBA8 per-layer tile (`260×260` transparent premultiplied).
/// `rgba8: None` represents a verified transparent empty tile (0 pixel bytes, 0 GPU slots).
#[derive(Clone)]
pub struct CachedLayerTile {
    pub rgba8: Option<Arc<Vec<u8>>>,
    pub validated_seq: u64,
    pub pending_assets: usize,
    pub rendered_objects: usize,
    /// Monotonic O(1) LRU touch stamp managed internally by `WorldTileManager` (`EW24-05`).
    pub(crate) lru_tick: u64,
}

/// Cached isolated CPU RGBA8 dynamic per-layer tile (animated media and/or peer previews)
/// prepared asynchronously off the UI thread, fenced by `validated_seq`, `dynamic_sig`, and `request_gen`.
#[derive(Clone)]
pub struct CachedDynamicLayerTile {
    pub rgba8: Option<Arc<Vec<u8>>>,
    pub validated_seq: u64,
    pub dynamic_sig: u64,
    pub request_gen: u64,
    pub pending_assets: usize,
}

/// One chronological item inside a GPU static tile bake plan (`TRL-09-B`, Contract B).
#[derive(Clone, Debug)]
pub enum GpuTileItem {
    BrushStroke(Box<GpuTileBrushStroke>),
    LegacyCapsule {
        pts: Vec<[f32; 2]>,
        outer: f32,
        sub_scale: f32,
        color: [f32; 4],
        erase: bool,
        preserve_alpha: bool,
    },
    RectPatchFill {
        start_x: f32,
        start_y: f32,
        size_x: f32,
        size_y: f32,
        bounds: [u32; 4],
        color: [f32; 4],
        preserve_alpha: bool,
        mask: Arc<GrayFrame>,
    },
    RectPatchBlend {
        start_x: f32,
        start_y: f32,
        size_x: f32,
        size_y: f32,
        bounds: [u32; 4],
        preserve_alpha: bool,
        rgba: Arc<RgbaFrame>,
        mask: Arc<GrayFrame>,
    },
    RectRgbaOver {
        start_x: f32,
        start_y: f32,
        size_x: f32,
        size_y: f32,
        bounds: [u32; 4],
        preserve_alpha: bool,
        /// `true` when `rgba` is already premultiplied (e.g. `Summary`); `false` for straight RGBA8 (`DirectMedia`).
        premul: bool,
        /// `true` when nearest-neighbor sampling is required (matching `composite_media_in_tile` & tight `Summary` rects).
        nearest: bool,
        rgba: Arc<RgbaFrame>,
    },
}

/// Planned `TRL-CHK` / `REV-01` `Rgba16Unorm` checkpoint emission target during a GPU tile bake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuCheckpointTarget {
    /// 0-based index into [`GpuTileBakeJob::items`]: emit the `Rgba16Unorm` snapshot immediately
    /// after executing `items[after_item_idx]`.
    pub after_item_idx: usize,
    pub cutoff_rev: u64,
    pub prefix_len: usize,
    pub prefix_fingerprint: [u8; 32],
    pub rendered_objects: usize,
    pub slot_kind: SlotKind,
}

/// Self-contained GPU static bake job for one `(tile, layer)` (`TRL-09-B`, Contract B).
#[derive(Clone, Debug)]
pub struct GpuTileBakeJob {
    pub key: LayerTileKey,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub is_review: bool,
    pub aliased: bool,
    pub base_checkpoint_rgba16: Option<Arc<Vec<u16>>>,
    pub base_rendered_objects: usize,
    pub items: Vec<GpuTileItem>,
    pub checkpoint_targets: Vec<GpuCheckpointTarget>,
    pub total_rendered_objects: usize,
}

/// Result of extracting a GPU static tile bake plan for `(tile, layer)`.
#[derive(Clone, Debug)]
pub enum LayerTileGpuPlan {
    /// Layer tile has zero visible content at `validated_seq` (caller may mark empty immediately).
    Empty { validated_seq: u64 },
    /// Tile is eligible and ready for GPU compute rasterization.
    Ready(GpuTileBakeJob),
    /// Tile requires CPU worker fallback (pending assets, `> 4096×` zoom, huge capsule, or budget cap).
    FallbackCpu,
}

/// Parameters for [`WorldTileManager::schedule_view_layers`], integrating per-layer visibility,
/// active-layer priority, and `TRL-09-A` GPU-satisfied mip skipping.
pub struct ScheduleViewRequest<'a> {
    pub view: &'a Viewport,
    pub target_lod: u8,
    pub active_layer: u8,
    /// Bitmask of visible layers (`opacity > 0 && !hidden`).
    pub visible_layer_mask: u8,
    pub visible_tiles: &'a [TileKey],
    /// `(tile, layer)` pairs already satisfied on GPU (resident static or TRL-09-A complete mip).
    /// Skipped for CPU scheduling and cancelled if queued.
    pub gpu_satisfied: &'a BTreeSet<LayerTileKey>,
    pub missing_no_fallback: &'a [LayerTileKey],
    pub stale_same_lod: &'a BTreeSet<LayerTileKey>,
    pub allow_prefetch: bool,
}

struct ScheduledLayerPlan<'a> {
    ordered_layers: &'a [u8],
    cold_coarse: &'a BTreeMap<LayerTileKey, bool>,
    overview_layer_keys: &'a BTreeSet<LayerTileKey>,
    coarse_prefetch: &'a [TileKey],
    pan_ring: &'a [TileKey],
}

#[derive(Clone, Debug, Default)]
pub struct TileManagerStats {
    pub cpu_cache_tiles: usize,
    pub cpu_cache_empty_tiles: usize,
    pub cpu_cache_bytes: usize,
    pub dynamic_tile_cache_bytes: usize,
    pub live_handoff_bytes: usize,
    pub pending_jobs: usize,
    pub pending_dynamic_jobs: usize,
    pub disk_hits: u64,
    pub disk_writes: u64,
    pub preserved_tiles_validated: u64,
    pub compose_errors: u64,
    /// Monotonic count of static per-layer tiles CPU-rasterized per layer (excludes cache/disk hits).
    pub static_tiles_baked_by_layer: [u64; LAYER_COUNT],
    /// Monotonic total of static per-layer tiles CPU-rasterized across all layers.
    pub static_tiles_baked_total: u64,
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

struct LiveHandoffEntry {
    base_world_rev: u64,
    base_head_op: Option<OpId>,
    strokes: BTreeSet<StrokeId>,
    last_stroke: StrokeId,
    seq: u64,
    rgba8: Arc<Vec<u8>>,
    pre_last: Option<(BTreeSet<StrokeId>, u64, Arc<Vec<u8>>)>,
}

struct PatchHandoffEntry {
    min_static_seq: u64,
    base_world_rev: u64,
    base_head_op: Option<OpId>,
    patch_id: Option<PatchId>,
    rgba8: Arc<Vec<u8>>,
}

fn world_head_op_id(world: &WorldState, rev: u64) -> Option<OpId> {
    if rev == 0 {
        return None;
    }
    world.event_at(rev).map(|ev| ev.op.id)
}

struct FallbackCandidate {
    valid: bool,
    full: bool,
    min_seq: u64,
    lod: u8,
    /// `None` entry inside `sources` indicates a verified transparent empty source tile.
    sources: Vec<(TileKey, Option<Arc<Vec<u8>>>)>,
}

struct CachedLiveFallbackBase {
    seq: u64,
    rgba: Option<Arc<Vec<u8>>>,
    coarse_fallback: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct OverviewLayersCacheKey {
    scope_gen: u64,
    overview_tiles_gen: u64,
    /// `None` when `overview_tiles.len() * populated_visible_layers <= cap` (radial order cannot
    /// change the output set); otherwise quantized to a coarse overview-tile cell (`EW24-05`).
    overview_center_cell: Option<(i128, i128)>,
    world_revision: u64,
    layers_revision: u64,
    active_layer: u8,
    visible_layer_mask: u8,
    layer_edit_seqs: [u64; LAYER_COUNT],
}

/// Overflow-safe squared radial distance in 1/256-tile units from `center` to `tile`'s center.
fn tile_radial_dist2(tile: TileKey, center: (i128, i128)) -> u128 {
    let span = tile_span(tile.lod).max(1);
    let axis_sub = |t_coord: i128, c: i128| -> u128 {
        let q = c.div_euclid(span);
        let r = c.rem_euclid(span);
        let r_sub = if span >= 256 { r / (span / 256) } else { r.saturating_mul(256) / span };
        let d_tile = t_coord.saturating_sub(q);
        d_tile.saturating_mul(256).saturating_add(128).saturating_sub(r_sub).unsigned_abs()
    };
    let dx = axis_sub(tile.tx, center.0);
    let dy = axis_sub(tile.ty, center.1);
    dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
}

#[derive(Default)]
struct TileContentMemo {
    scope_gen: u64,
    entries: HashMap<LayerTileKey, (u64, bool)>,
    spatial_queries: u64,
}

/// Manages per-layer world-space LOD tiles across scope boundaries, per-layer dirty-rect edits,
/// background workers, hidden-first CPU LRU cache, async dynamic layer cache, isolated live
/// brush/blend/fill handoffs, and optional `KLTIL01\0` per-layer disk cache.
pub struct WorldTileManager {
    budget: TileBudget,
    scope: Option<ScopeKey>,
    scope_gen: Arc<AtomicU64>,
    view_gen: Arc<AtomicU64>,
    patch_assets_gen: u64,
    dynamic_req_gen: u64,
    scene: Option<Arc<WorldSceneIndex>>,
    hidden_layers: u8,
    active_layer: u8,
    layer_dirty_logs: [DirtyLog; LAYER_COUNT],
    cpu_cache: BTreeMap<LayerTileKey, CachedLayerTile>,
    cpu_pixel_keys: BTreeSet<LayerTileKey>,
    cpu_empty_lru: BTreeMap<(u64, LayerTileKey), ()>,
    cpu_layer_lod_counts: BTreeMap<(u8, u8), usize>,
    cpu_lru_clock: u64,
    cpu_pixel_tiles: usize,
    cpu_empty_tiles: usize,
    cpu_bytes: usize,
    tile_content_memo: std::sync::Mutex<TileContentMemo>,
    current_target_lod: Option<u8>,
    current_visible_tiles: BTreeSet<TileKey>,
    current_prefetch_tiles: BTreeSet<TileKey>,
    #[cfg(test)]
    last_schedule_content_queries: usize,
    dynamic_cache: BTreeMap<LayerTileKey, CachedDynamicLayerTile>,
    dynamic_lru: VecDeque<LayerTileKey>,
    dynamic_bytes: usize,
    live_handoff: BTreeMap<LayerTileKey, LiveHandoffEntry>,
    live_handoff_lru: VecDeque<LayerTileKey>,
    live_blend_handoff: BTreeMap<LayerTileKey, PatchHandoffEntry>,
    overview_tiles: BTreeSet<TileKey>,
    overview_tiles_gen: u64,
    overview_center_world: (i128, i128),
    overview_layers_cache: Option<(OverviewLayersCacheKey, BTreeSet<LayerTileKey>)>,
    #[cfg(test)]
    overview_layers_recomputes: usize,
    active_stroke_tiles: BTreeSet<LayerTileKey>,
    active_local_stroke: Option<(u8, StrokeId)>,
    active_local_tiles: BTreeSet<LayerTileKey>,
    /// Per-stroke cached provisional fallback base keyed by `LayerTileKey` (`EW24-03`).
    live_fallback_base_cache: BTreeMap<LayerTileKey, CachedLiveFallbackBase>,
    #[cfg(test)]
    live_fallback_synth_calls: usize,
    provisional_live_tiles: BTreeMap<LayerTileKey, (StrokeId, u64)>,
    failed_decode_hashes: BTreeSet<AssetHash>,
    failed_decode_lru: VecDeque<AssetHash>,
    /// Tiles currently owned by the L6 GPU static baker `(scope_gen, validated_seq)` so CPU
    /// workers skip duplicate baking while allowing instant CPU fallback on `cancel_gpu_tile_inflight`.
    gpu_inflight: BTreeMap<LayerTileKey, (u64, u64)>,
    /// True while the L6 GPU static baker (`TRL-09-B`) is active on the current presentation
    /// frame, suppressing off-screen CPU `pan_ring` / `coarse_prefetch` worker spin at deep zoom.
    gpu_brush_active: bool,
    compose_errors: Arc<AtomicU64>,
    static_baked_by_layer: Arc<[AtomicU64; LAYER_COUNT]>,
    checkpoints: Arc<std::sync::Mutex<BakedCheckpointStore>>,
    #[cfg(not(target_arch = "wasm32"))]
    pool: pool::WorkerPool,
    #[cfg(target_arch = "wasm32")]
    media_wasm: DecodedMediaStore,
    #[cfg(target_arch = "wasm32")]
    patches_wasm: std::sync::Mutex<DecodedPatchStore>,
    stats: TileManagerStats,
}

impl WorldTileManager {
    pub fn new(budget: TileBudget, disk_cache_dir: Option<std::path::PathBuf>) -> Self {
        let initial_sg = NEXT_SCOPE_GEN.fetch_add(1, Ordering::AcqRel);
        let scope_gen = Arc::new(AtomicU64::new(initial_sg));
        let view_gen = Arc::new(AtomicU64::new(1));
        let compose_errors = Arc::new(AtomicU64::new(0));
        let static_baked_by_layer = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let checkpoints = Arc::new(std::sync::Mutex::new(BakedCheckpointStore::new(budget.checkpoint_cache_bytes, initial_sg)));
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
                checkpoints: Arc::clone(&checkpoints),
                disk_dir: disk_cache_dir,
                disk_max_bytes: budget.disk_cache_bytes,
                compose_errors: Arc::clone(&compose_errors),
                static_baked_by_layer: Arc::clone(&static_baked_by_layer),
            })
        };
        #[cfg(target_arch = "wasm32")]
        let _ = disk_cache_dir;
        Self {
            budget,
            scope: None,
            scope_gen,
            view_gen,
            patch_assets_gen: 1,
            dynamic_req_gen: 1,
            scene: None,
            hidden_layers: 0,
            active_layer: 0,
            layer_dirty_logs: std::array::from_fn(|_| DirtyLog::default()),
            cpu_cache: BTreeMap::new(),
            cpu_pixel_keys: BTreeSet::new(),
            cpu_empty_lru: BTreeMap::new(),
            cpu_layer_lod_counts: BTreeMap::new(),
            cpu_lru_clock: 0,
            cpu_pixel_tiles: 0,
            cpu_empty_tiles: 0,
            cpu_bytes: 0,
            tile_content_memo: std::sync::Mutex::new(TileContentMemo { scope_gen: initial_sg, ..Default::default() }),
            current_target_lod: None,
            current_visible_tiles: BTreeSet::new(),
            current_prefetch_tiles: BTreeSet::new(),
            #[cfg(test)]
            last_schedule_content_queries: 0,
            dynamic_cache: BTreeMap::new(),
            dynamic_lru: VecDeque::new(),
            dynamic_bytes: 0,
            live_handoff: BTreeMap::new(),
            live_handoff_lru: VecDeque::new(),
            live_blend_handoff: BTreeMap::new(),
            overview_tiles: BTreeSet::new(),
            overview_tiles_gen: 0,
            overview_center_world: (0, 0),
            overview_layers_cache: None,
            #[cfg(test)]
            overview_layers_recomputes: 0,
            active_stroke_tiles: BTreeSet::new(),
            active_local_stroke: None,
            active_local_tiles: BTreeSet::new(),
            live_fallback_base_cache: BTreeMap::new(),
            #[cfg(test)]
            live_fallback_synth_calls: 0,
            provisional_live_tiles: BTreeMap::new(),
            failed_decode_hashes: BTreeSet::new(),
            failed_decode_lru: VecDeque::new(),
            gpu_inflight: BTreeMap::new(),
            gpu_brush_active: false,
            compose_errors,
            static_baked_by_layer,
            checkpoints,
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

    /// Identity of the active `(activation, account_hash, canvas)` scope, independent of `review_end`.
    pub fn canvas_scope_id(&self) -> Option<(u64, [u8; 32], CanvasId)> {
        self.scope.as_ref().map(|s| (s.activation, s.account_hash, s.canvas))
    }

    pub fn patch_assets_gen(&self) -> u64 {
        self.patch_assets_gen
    }

    pub fn layer_edit_seq(&self, layer: u8) -> u64 {
        self.layer_dirty_logs.get(usize::from(layer)).map_or(0, DirtyLog::current_seq)
    }

    pub fn layer_full_invalidation_seq(&self, layer: u8) -> u64 {
        self.layer_dirty_logs.get(usize::from(layer)).map_or(0, DirtyLog::full_invalidation_seq)
    }

    pub fn layer_dirty_rects_since(&self, layer: u8, since_seq: u64) -> Option<Vec<WorldRect>> {
        self.layer_dirty_logs.get(usize::from(layer))?.dirty_rects_since(since_seq)
    }

    pub fn is_layer_tile_valid_at(&self, key: LayerTileKey, validated_seq: u64) -> bool {
        self.layer_dirty_logs.get(usize::from(key.layer)).is_some_and(|dl| dl.is_tile_valid(key.tile, validated_seq))
    }

    pub fn set_active_stroke_tiles(&mut self, tiles: BTreeSet<LayerTileKey>) {
        self.active_stroke_tiles = tiles;
    }

    pub fn active_stroke_tiles(&self) -> &BTreeSet<LayerTileKey> {
        &self.active_stroke_tiles
    }

    pub fn is_live_layer_tile_provisional(&self, key: LayerTileKey) -> bool {
        self.provisional_live_tiles.contains_key(&key)
    }

    pub fn scene(&self) -> Option<&Arc<WorldSceneIndex>> {
        self.scene.as_ref()
    }

    pub fn hidden_layers(&self) -> u8 {
        self.hidden_layers
    }

    pub fn overview_pin_cap(&self) -> usize {
        if self.budget.gpu_layers <= 256 || self.budget.reserved_fallback_slots < OVERVIEW_PIN_CAP_DESKTOP {
            OVERVIEW_PIN_CAP_CONSERVATIVE
        } else {
            OVERVIEW_PIN_CAP_DESKTOP
        }
    }

    pub fn overview_tile_cap(&self) -> usize {
        if self.budget.gpu_layers <= 256 { OVERVIEW_TILE_CAP_CONSERVATIVE } else { OVERVIEW_TILE_CAP_DESKTOP }
    }

    pub fn overview_tiles(&self) -> &BTreeSet<TileKey> {
        &self.overview_tiles
    }

    pub fn is_overview_tile(&self, tile: TileKey) -> bool {
        self.overview_tiles.contains(&tile)
    }

    fn overview_layers_cache_key(&self, scene: &WorldSceneIndex, visible_layer_mask: u8) -> OverviewLayersCacheKey {
        let cap = self.overview_pin_cap();
        let populated_visible_layers = (0..LAYER_COUNT).filter(|&l| (visible_layer_mask & (1u8 << l)) != 0 && scene.layer_object_count(l as u8) > 0).count();
        let overview_center_cell = if self.overview_tiles.len().saturating_mul(populated_visible_layers) <= cap {
            None
        } else {
            let min_lod = self.overview_tiles.iter().map(|t| t.lod).min().unwrap_or(MAX_TILE_LOD);
            let step = (tile_span(min_lod) / 4).max(1);
            Some((self.overview_center_world.0.div_euclid(step), self.overview_center_world.1.div_euclid(step)))
        };
        OverviewLayersCacheKey {
            scope_gen: self.scope_gen.load(Ordering::Acquire),
            overview_tiles_gen: self.overview_tiles_gen,
            overview_center_cell,
            world_revision: scene.world().revision,
            layers_revision: scene.layers_revision(),
            active_layer: self.active_layer,
            visible_layer_mask,
            layer_edit_seqs: std::array::from_fn(|l| self.layer_dirty_logs.get(l).map_or(0, DirtyLog::current_seq)),
        }
    }

    fn compute_overview_tiles_for_layers(&self, scene: &WorldSceneIndex, visible_layer_mask: u8) -> BTreeSet<LayerTileKey> {
        let mut out = BTreeSet::new();
        let cap = self.overview_pin_cap();
        let ordered_layers = self.ordered_populated_layers(scene, visible_layer_mask);
        let center = self.overview_center_world;
        let mut tiles: Vec<TileKey> = self.overview_tiles.iter().copied().collect();
        tiles.sort_unstable_by_key(|t| {
            (std::cmp::Reverse(t.lod), tile_radial_dist2(*t, center), t.tx.unsigned_abs().saturating_add(t.ty.unsigned_abs()), t.tx, t.ty)
        });
        for tile in tiles {
            for &layer in &ordered_layers {
                if out.len() >= cap {
                    return out;
                }
                let lkey = LayerTileKey::new(tile, layer);
                if scene.layer_tile_has_logical_content(lkey) {
                    out.insert(lkey);
                }
            }
        }
        out
    }

    /// Return the bounded set of populated `(overview_tile, layer)` keys for visible layers,
    /// prioritized from coarsest (`LOD 97` / `MAX_TILE_LOD`) descending so the root overview tier
    /// is always pinned first under conservative slot caps.
    pub fn overview_tiles_for_layers(&self, visible_layer_mask: u8) -> BTreeSet<LayerTileKey> {
        let Some(scene) = self.scene.as_ref() else {
            return BTreeSet::new();
        };
        let cache_key = self.overview_layers_cache_key(scene, visible_layer_mask);
        if let Some((cached_key, cached_set)) = &self.overview_layers_cache
            && *cached_key == cache_key
        {
            return cached_set.clone();
        }
        self.compute_overview_tiles_for_layers(scene, visible_layer_mask)
    }

    /// Cached variant of [`Self::overview_tiles_for_layers`] keyed by `(scope_gen,
    /// overview_tiles_gen, world_revision, layers_revision, active_layer, visible_layer_mask,
    /// layer_edit_seqs)` so repeated calls across scheduling and GPU pin sync execute in O(1).
    pub fn overview_tiles_for_layers_cached(&mut self, visible_layer_mask: u8) -> BTreeSet<LayerTileKey> {
        let Some(scene) = self.scene.as_ref() else {
            self.overview_layers_cache = None;
            return BTreeSet::new();
        };
        let cache_key = self.overview_layers_cache_key(scene, visible_layer_mask);
        if let Some((cached_key, cached_set)) = &self.overview_layers_cache
            && *cached_key == cache_key
        {
            return cached_set.clone();
        }
        let computed = self.compute_overview_tiles_for_layers(scene, visible_layer_mask);
        #[cfg(test)]
        {
            self.overview_layers_recomputes = self.overview_layers_recomputes.saturating_add(1);
        }
        self.overview_layers_cache = Some((cache_key, computed.clone()));
        computed
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn drain_failed_tiles(&mut self) -> Vec<(LayerTileKey, u64, String)> {
        self.pool.drain_failed_tiles()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn persistent_compose_error(&self, key: LayerTileKey) -> Option<(u64, String)> {
        self.pool.persistent_compose_error(key)
    }

    /// Return `true` when static compose retries for `key` at the layer's current edit sequence
    /// have been exhausted (so GPU/CPU presenters stop treating it as actively refining until a
    /// subsequent edit or scope reset).
    pub fn is_layer_tile_exhausted(&self, key: LayerTileKey) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.is_tile_compose_exhausted(key, self.layer_edit_seq(key.layer))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = key;
            false
        }
    }

    /// Return the earliest active worker retry-backoff remaining duration, or `None` when no retry
    /// backoff timer is pending (`EW24-04`). Lock-free in the common zero-failure case.
    pub fn next_retry_backoff_remaining(&self) -> Option<std::time::Duration> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.next_retry_backoff_remaining()
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    }

    /// O(1) check whether `cpu_cache` currently holds at least one tile (pixel or verified-empty)
    /// for `(layer, lod)`.
    pub fn has_cpu_cached_layer_lod(&self, layer: u8, lod: u8) -> bool {
        self.cpu_layer_lod_counts.get(&(layer, lod)).copied().unwrap_or(0) > 0
    }

    fn inc_cpu_lod_count(&mut self, key: LayerTileKey) {
        let count = self.cpu_layer_lod_counts.entry((key.layer, key.tile.lod)).or_insert(0);
        *count = count.saturating_add(1);
    }

    fn dec_cpu_lod_count(&mut self, key: LayerTileKey) {
        let lod_key = (key.layer, key.tile.lod);
        if let Some(count) = self.cpu_layer_lod_counts.get_mut(&lod_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.cpu_layer_lod_counts.remove(&lod_key);
            }
        }
    }

    pub fn record_live_blend_layer_handoff(&mut self, key: LayerTileKey, min_static_seq: u64, rgba8: Arc<Vec<u8>>) {
        if usize::from(key.layer) >= LAYER_COUNT || rgba8.len() != TILE_RGBA_BYTES {
            return;
        }
        if !self.live_blend_handoff.contains_key(&key)
            && self.live_blend_handoff.len() >= MAX_LIVE_BLEND_HANDOFF_TILES
            && let Some(oldest) = self.live_blend_handoff.keys().next().copied()
        {
            self.live_blend_handoff.remove(&oldest);
        }
        let (world_rev, head_op) = self.scene.as_ref().map_or((0, None), |s| {
            let w = s.world();
            (w.revision, world_head_op_id(w, w.revision))
        });
        self.live_blend_handoff.insert(key, PatchHandoffEntry { min_static_seq, base_world_rev: world_rev, base_head_op: head_op, patch_id: None, rgba8 });
    }

    pub fn get_live_blend_layer_handoff(&self, key: LayerTileKey) -> Option<&Arc<Vec<u8>>> {
        self.live_blend_handoff.get(&key).map(|e| &e.rgba8)
    }

    /// Stamp a newly committed `PatchKind::Fill` onto isolated Layer `patch.layer` RGBA8 for all
    /// intersecting tiles in `visible_tiles`, placing the result into the per-layer handoff cache
    /// so Paint Bucket renders immediately on Frame 0 at the exact layer z-index, opacity, blend
    /// mode, and Alpha Lock without any screen-space overlay hacks.
    pub fn apply_committed_fill_patch_handoff(&mut self, patch: &RasterPatch, mask: &GrayFrame, visible_tiles: &[TileKey]) {
        if usize::from(patch.layer) >= LAYER_COUNT || visible_tiles.is_empty() {
            return;
        }
        let Ok(prect) = patch_world_rect(patch) else {
            return;
        };
        let cur_seq = self.layer_edit_seq(patch.layer);
        let (world_rev, head_op) = self.scene.as_ref().map_or((0, None), |s| {
            let w = s.world();
            (w.revision, world_head_op_id(w, w.revision))
        });
        for &tile in visible_tiles {
            if !prect.intersects(&tile.physical_rect()) {
                continue;
            }
            let key = LayerTileKey::new(tile, patch.layer);
            let base = self.resolve_handoff_base_for_layer_tile(key);
            if let Ok(Some(rgba8)) = composite_fill_patch_onto_layer_rgba8(key, patch, mask, base.as_deref().map(Vec::as_slice)) {
                if !self.live_blend_handoff.contains_key(&key)
                    && self.live_blend_handoff.len() >= MAX_LIVE_BLEND_HANDOFF_TILES
                    && let Some(oldest) = self.live_blend_handoff.keys().next().copied()
                {
                    self.live_blend_handoff.remove(&oldest);
                }
                self.live_blend_handoff.insert(
                    key,
                    PatchHandoffEntry {
                        min_static_seq: cur_seq,
                        base_world_rev: world_rev,
                        base_head_op: head_op,
                        patch_id: Some(patch.id),
                        rgba8: Arc::new(rgba8),
                    },
                );
            }
        }
    }

    fn resolve_handoff_base_for_layer_tile(&mut self, key: LayerTileKey) -> Option<Arc<Vec<u8>>> {
        if let Some(valid) = self.get_valid_layer_tile(key) {
            return valid.rgba8;
        }
        let stale_cpu = self.get_any_layer_tile(key);
        let cpu_seq = stale_cpu.as_ref().map_or(0, |c| c.validated_seq);
        if let Some(blend) = self.live_blend_handoff.get(&key)
            && blend.min_static_seq >= cpu_seq
        {
            return Some(Arc::clone(&blend.rgba8));
        }
        if let Some(handoff) = self.live_handoff.get(&key)
            && handoff.seq >= cpu_seq
        {
            return Some(Arc::clone(&handoff.rgba8));
        }
        stale_cpu.and_then(|c| c.rgba8)
    }

    fn compute_overview_tiles(&self, view: &Viewport, target_lod: u8) -> BTreeSet<TileKey> {
        let cpu_slots = self.budget.cpu_cache_bytes / TILE_RGBA_BYTES;
        let cap = self.overview_tile_cap().min(cpu_slots.saturating_sub(1));
        let mut out = BTreeSet::new();
        let Ok(rect) = viewport_world_rect(view) else {
            return out;
        };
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
        for ty in -1_i128..=0 {
            for tx in -1_i128..=0 {
                if out.len() >= cap {
                    return out;
                }
                out.insert(TileKey { lod: MAX_TILE_LOD, tx, ty });
            }
        }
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
    /// Causes ZERO tile invalidations and ZERO CPU rasterizations: cached tiles for hidden layers
    /// remain valid in RAM (yielded first under LRU pressure) and unhide in 0 ms. Drops queued
    /// (non-inflight) worker jobs for newly hidden layers.
    pub fn set_hidden_layers(&mut self, hidden_layers: u8) {
        if self.hidden_layers == hidden_layers {
            return;
        }
        let newly_hidden = hidden_layers & !self.hidden_layers;
        self.hidden_layers = hidden_layers;
        #[cfg(not(target_arch = "wasm32"))]
        if newly_hidden != 0 {
            self.pool.drop_queued_jobs_for_layers(newly_hidden);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = newly_hidden;
    }

    pub fn stats(&self) -> TileManagerStats {
        #[cfg(not(target_arch = "wasm32"))]
        let (pending_jobs, pending_dynamic_jobs) = (self.pool.pending_count(), self.pool.pending_dynamic_count());
        #[cfg(target_arch = "wasm32")]
        let (pending_jobs, pending_dynamic_jobs) = (0, 0);
        let static_tiles_baked_by_layer: [u64; LAYER_COUNT] =
            std::array::from_fn(|l| self.static_baked_by_layer.get(l).map_or(0, |a| a.load(Ordering::Relaxed)));
        let static_tiles_baked_total: u64 = static_tiles_baked_by_layer.iter().copied().sum();
        TileManagerStats {
            cpu_cache_tiles: self.cpu_pixel_tiles,
            cpu_cache_empty_tiles: self.cpu_empty_tiles,
            cpu_cache_bytes: self.cpu_bytes,
            dynamic_tile_cache_bytes: self.dynamic_bytes,
            live_handoff_bytes: self.live_handoff.len().saturating_mul(TILE_RGBA_BYTES),
            pending_jobs,
            pending_dynamic_jobs,
            disk_hits: self.stats.disk_hits,
            disk_writes: self.stats.disk_writes,
            preserved_tiles_validated: self.stats.preserved_tiles_validated,
            compose_errors: self.compose_errors.load(Ordering::Relaxed),
            static_tiles_baked_by_layer,
            static_tiles_baked_total,
        }
    }

    /// Read-only snapshot of `TRL-CHK` / `REV-01` baked history checkpoint cache occupancy and stats.
    pub fn checkpoint_stats(&self) -> BakedCheckpointStats {
        self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).stats()
    }

    #[inline]
    fn is_review_scope(&self) -> bool {
        self.scope.as_ref().is_some_and(|s| s.review_end.is_some())
    }

    /// Hard purge on account, activation, canvas, or live-vs-review mode change.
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
            self.scene = Some(scene);
        } else {
            self.update_scene(scene, &SceneDirtyDelta::full_all_layers());
        }
    }

    /// Immediately cancel all jobs and discard all cached tiles (called on account/canvas/activation switch).
    pub fn purge_scope(&mut self) {
        self.purge_scope_inner(true);
    }

    fn purge_scope_inner(&mut self, clear_asset_stores: bool) {
        let new_sg = NEXT_SCOPE_GEN.fetch_add(1, Ordering::AcqRel);
        self.scope_gen.store(new_sg, Ordering::Release);
        self.view_gen.fetch_add(1, Ordering::AcqRel);
        self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
        self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).reset_scope(new_sg);
        crate::world_brush::clear_stroke_dab_cache();
        for dl in &mut self.layer_dirty_logs {
            dl.reset();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.cancel_all();
            self.pool.sync_all_dirty_logs(&self.layer_dirty_logs);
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
        self.cpu_cache.clear();
        self.cpu_pixel_keys.clear();
        self.cpu_empty_lru.clear();
        self.cpu_layer_lod_counts.clear();
        self.cpu_lru_clock = 0;
        self.cpu_pixel_tiles = 0;
        self.cpu_empty_tiles = 0;
        self.cpu_bytes = 0;
        {
            let mut memo = self.tile_content_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            memo.entries.clear();
            memo.scope_gen = new_sg;
        }
        self.current_target_lod = None;
        self.current_visible_tiles.clear();
        self.current_prefetch_tiles.clear();
        self.dynamic_cache.clear();
        self.dynamic_lru.clear();
        self.dynamic_bytes = 0;
        self.live_handoff.clear();
        self.live_handoff_lru.clear();
        self.live_blend_handoff.clear();
        self.overview_tiles.clear();
        self.overview_tiles_gen = self.overview_tiles_gen.saturating_add(1);
        self.overview_center_world = (0, 0);
        self.overview_layers_cache = None;
        self.active_stroke_tiles.clear();
        self.active_local_stroke = None;
        self.active_local_tiles.clear();
        self.live_fallback_base_cache.clear();
        self.provisional_live_tiles.clear();
        self.failed_decode_hashes.clear();
        self.failed_decode_lru.clear();
        self.gpu_inflight.clear();
    }

    /// Update the scene snapshot within the SAME `ScopeKey` using exact per-layer dirty rects.
    ///
    /// - Empty `delta` (`Edit::UpdateLayer`, `Edit::ReorderLayers`, `Rename`, etc.) performs ZERO
    ///   tile invalidations, ZERO job cancellations, and ZERO rasterizations.
    /// - Edits on Layer `K` advance ONLY `layer_dirty_logs[K]`, leaving all layers `j != K` valid.
    pub fn update_scene(&mut self, scene: Arc<WorldSceneIndex>, delta: &SceneDirtyDelta) {
        self.scene = Some(Arc::clone(&scene));
        if delta.is_empty() {
            return;
        }
        for l in 0..LAYER_COUNT {
            let layer = l as u8;
            let bit = 1u8 << l;
            if (delta.full_layers & bit) != 0 {
                if let Some(dl) = self.layer_dirty_logs.get_mut(l) {
                    dl.invalidate_all();
                }
                self.live_handoff.retain(|k, _| k.layer != layer);
                self.live_handoff_lru.retain(|k| k.layer != layer);
                self.live_blend_handoff.retain(|k, _| k.layer != layer);
                self.live_fallback_base_cache.retain(|k, _| k.layer != layer);
                self.provisional_live_tiles.retain(|k, _| k.layer != layer);
                self.gpu_inflight.retain(|k, _| k.layer != layer);
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(dl) = self.layer_dirty_logs.get(l) {
                    self.pool.sync_layer_dirty_log(layer, dl, None);
                }
                continue;
            }
            let layer_rects: Vec<WorldRect> = delta.rects.iter().filter(|r| (r.layer_mask & bit) != 0).map(|r| r.rect).collect();
            if layer_rects.is_empty() {
                continue;
            }
            let cur_seq = if let Some(dl) = self.layer_dirty_logs.get_mut(l) {
                for &rect in &layer_rects {
                    dl.push_rect(rect);
                }
                dl.current_seq()
            } else {
                0
            };
            self.invalidate_stale_live_handoffs_for_layer(layer, &scene, &layer_rects);
            self.invalidate_stale_patch_handoffs_for_layer(layer, &scene, &layer_rects, cur_seq);
            if !self.live_fallback_base_cache.is_empty() {
                self.live_fallback_base_cache.retain(|k, _| k.layer != layer || !layer_rects.iter().any(|r| r.intersects(&k.tile.physical_rect())));
            }
            if !self.gpu_inflight.is_empty()
                && let Some(dl) = self.layer_dirty_logs.get(l)
            {
                self.gpu_inflight.retain(|k, &mut (_, iseq)| k.layer != layer || dl.is_tile_valid(k.tile, iseq));
            }
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(dl) = self.layer_dirty_logs.get(l) {
                self.pool.sync_layer_dirty_log(layer, dl, Some(&layer_rects));
            }
        }
    }

    fn invalidate_stale_live_handoffs_for_layer(&mut self, layer: u8, scene: &WorldSceneIndex, rects: &[WorldRect]) {
        if self.live_handoff.is_empty() || rects.is_empty() {
            return;
        }
        let mut drop_keys = Vec::new();
        for (&key, entry) in &self.live_handoff {
            if key.layer != layer {
                continue;
            }
            let phys = key.tile.physical_rect();
            if !rects.iter().any(|r| r.intersects(&phys)) {
                continue;
            }
            if !self.is_handoff_chain_exact(key, scene, entry.base_world_rev, entry.base_head_op, &entry.strokes) {
                drop_keys.push(key);
            }
        }
        for key in drop_keys {
            self.live_handoff.remove(&key);
            if let Some(pos) = self.live_handoff_lru.iter().position(|k| *k == key) {
                self.live_handoff_lru.remove(pos);
            }
        }
    }

    /// Return `true` if ANY object on `key.layer` intersecting `key.tile.physical_rect()` changed
    /// after `base_world_rev` (visible OR hidden/undone, direct OR sub-pixel summary) outside the
    /// handoff's own `owned_strokes` / `owned_patch`, or if history rebased/exceeded the bounded
    /// walk window.
    fn has_unowned_layer_tile_changes_after(
        key: LayerTileKey,
        scene: &WorldSceneIndex,
        base_world_rev: u64,
        base_head_op: Option<OpId>,
        owned_strokes: Option<&BTreeSet<StrokeId>>,
        owned_patch: Option<PatchId>,
    ) -> bool {
        let world = scene.world();
        if world.revision < base_world_rev {
            return true;
        }
        if base_world_rev > 0 && world_head_op_id(world, base_world_rev) != base_head_op {
            return true;
        }
        let delta_revs = world.revision.saturating_sub(base_world_rev);
        if delta_revs == 0 {
            return false;
        }
        if delta_revs > MAX_EVENT_PAGE as u64 {
            return true;
        }
        let Ok(events) = world.iter_events_after(base_world_rev, delta_revs as usize) else {
            return true;
        };
        if (events.len() as u64) != delta_revs {
            return true;
        }
        let tile_rect = key.tile.physical_rect();
        for ev in events {
            let obj = match &ev.op.action {
                Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                    if owned_strokes.is_some_and(|s| s.contains(&stroke.id)) {
                        continue;
                    }
                    SceneObject::Stroke(stroke.id)
                }
                Edit::SetStrokeVisible { stroke, .. } => {
                    if owned_strokes.is_some_and(|s| s.contains(stroke)) {
                        return true;
                    }
                    SceneObject::Stroke(*stroke)
                }
                Edit::PlaceMedia { media } => SceneObject::Media(media.id),
                Edit::SetMediaVisible { media, .. } => SceneObject::Media(*media),
                Edit::AddPatch { patch } => {
                    if owned_patch == Some(patch.id) {
                        continue;
                    }
                    SceneObject::Patch(patch.id)
                }
                Edit::SetPatchVisible { patch, .. } => {
                    if owned_patch == Some(*patch) {
                        return true;
                    }
                    SceneObject::Patch(*patch)
                }
                Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => {
                    continue;
                }
            };
            let Some(entry) = scene.entry(obj) else {
                return true;
            };
            if entry.layer == key.layer && entry.rect.intersects(&tile_rect) {
                return true;
            }
        }
        false
    }

    fn invalidate_stale_patch_handoffs_for_layer(&mut self, layer: u8, scene: &WorldSceneIndex, rects: &[WorldRect], cur_seq: u64) {
        if self.live_blend_handoff.is_empty() || rects.is_empty() {
            return;
        }
        let world = scene.world();
        let mut drop_keys = Vec::new();
        for (&key, entry) in &mut self.live_blend_handoff {
            if key.layer != layer {
                continue;
            }
            let phys = key.tile.physical_rect();
            if !rects.iter().any(|r| r.intersects(&phys)) {
                continue;
            }
            let keep_committed_fill = entry.patch_id.is_some_and(|pid| {
                world.patches.get(&pid).is_some_and(|p| p.visible && p.patch.layer == key.layer)
                    && !Self::has_unowned_layer_tile_changes_after(key, scene, entry.base_world_rev, entry.base_head_op, None, Some(pid))
            });
            if keep_committed_fill {
                entry.min_static_seq = entry.min_static_seq.max(cur_seq);
            } else {
                drop_keys.push(key);
            }
        }
        for key in drop_keys {
            self.live_blend_handoff.remove(&key);
        }
    }

    fn is_handoff_chain_exact(
        &self,
        key: LayerTileKey,
        scene: &WorldSceneIndex,
        base_world_rev: u64,
        base_head_op: Option<OpId>,
        strokes: &BTreeSet<StrokeId>,
    ) -> bool {
        if strokes.is_empty() {
            return false;
        }
        let world = scene.world();
        if !strokes.iter().all(|sid| world.strokes.get(sid).is_some_and(|s| s.visible && s.stroke.layer == key.layer)) {
            return false;
        }
        !Self::has_unowned_layer_tile_changes_after(key, scene, base_world_rev, base_head_op, Some(strokes), None)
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

    pub fn is_decode_failed(&self, hash: &AssetHash) -> bool {
        self.failed_decode_hashes.contains(hash)
    }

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
        let pending_cpu: Vec<LayerTileKey> = self.cpu_cache.iter().filter(|(_, c)| c.pending_assets > 0).map(|(&k, _)| k).collect();
        for key in pending_cpu {
            if let Some(old) = self.cpu_cache.remove(&key) {
                self.dec_cpu_lod_count(key);
                if old.rgba8.is_some() {
                    self.cpu_pixel_keys.remove(&key);
                    self.cpu_bytes = self.cpu_bytes.saturating_sub(TILE_RGBA_BYTES);
                    self.cpu_pixel_tiles = self.cpu_pixel_tiles.saturating_sub(1);
                } else {
                    self.cpu_empty_lru.remove(&(old.lru_tick, key));
                    self.cpu_empty_tiles = self.cpu_empty_tiles.saturating_sub(1);
                }
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.remove_cpu_validated_seq(key);
            }
        }
        let pending_dyn: Vec<LayerTileKey> = self.dynamic_cache.iter().filter(|(_, c)| c.pending_assets > 0).map(|(&k, _)| k).collect();
        for key in pending_dyn {
            if let Some(old) = self.dynamic_cache.remove(&key) {
                if old.rgba8.is_some() {
                    self.dynamic_bytes = self.dynamic_bytes.saturating_sub(TILE_RGBA_BYTES);
                }
                self.dynamic_lru.retain(|k| *k != key);
            }
        }
    }

    /// Return bitmask of layers with indexed content intersecting `tile.physical_rect()`.
    pub fn tile_populated_layer_mask(&self, tile: TileKey) -> u8 {
        self.scene.as_ref().map_or(0, |s| s.tile_populated_layer_mask(tile))
    }

    fn memoized_layer_tile_has_content(&self, scene: &WorldSceneIndex, key: LayerTileKey) -> bool {
        let sg = self.scope_gen.load(Ordering::Acquire);
        let lseq = self.layer_edit_seq(key.layer);
        {
            let mut memo = self.tile_content_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if memo.scope_gen != sg {
                memo.entries.clear();
                memo.scope_gen = sg;
            }
            if let Some(&(cached_seq, has_content)) = memo.entries.get(&key)
                && cached_seq == lseq
            {
                return has_content;
            }
        }
        let has_content = scene.layer_tile_has_content(key);
        let mut memo = self.tile_content_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        memo.spatial_queries = memo.spatial_queries.saturating_add(1);
        if memo.scope_gen == sg {
            if memo.entries.len() >= MAX_TILE_CONTENT_MEMO_ENTRIES && !memo.entries.contains_key(&key) {
                memo.entries.retain(|k, (seq, _)| *seq == self.layer_edit_seq(k.layer));
                if memo.entries.len() >= MAX_TILE_CONTENT_MEMO_ENTRIES {
                    memo.entries.clear();
                }
            }
            memo.entries.insert(key, (lseq, has_content));
        }
        has_content
    }

    /// Diagnostic counter of spatial index queries executed on tile-content memo misses.
    pub fn tile_content_memo_spatial_queries(&self) -> u64 {
        self.tile_content_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).spatial_queries
    }

    /// Return `true` iff `key` is guaranteed transparent empty at the current scene state
    /// (either zero indexed objects/summaries intersect `(tile, layer)` OR a valid cached tile
    /// has verified `rgba8: None` with `pending_assets == 0`).
    pub fn is_layer_tile_empty(&self, key: LayerTileKey) -> bool {
        let l = usize::from(key.layer);
        if l >= LAYER_COUNT {
            return true;
        }
        let Some(scene) = self.scene.as_ref() else {
            return true;
        };
        if scene.layer_object_count(key.layer) == 0 {
            return true;
        }
        if let Some(cached) = self.cpu_cache.get(&key)
            && self.layer_dirty_logs.get(l).is_some_and(|dl| dl.is_tile_valid(key.tile, cached.validated_seq))
        {
            if cached.rgba8.is_none() && cached.pending_assets == 0 {
                return true;
            }
            if cached.rgba8.is_some() && cached.rendered_objects > 0 {
                return false;
            }
        }
        !self.memoized_layer_tile_has_content(scene, key)
    }

    /// Return `true` iff `key` is ready on CPU (either verified empty or valid cached tile).
    pub fn is_layer_tile_ready(&self, key: LayerTileKey) -> bool {
        self.is_layer_tile_empty(key) || self.has_valid_layer_tile(key)
    }

    /// Read-only check whether `key` currently has a valid entry in `cpu_cache`.
    pub fn has_valid_layer_tile(&self, key: LayerTileKey) -> bool {
        let Some(dl) = self.layer_dirty_logs.get(usize::from(key.layer)) else {
            return false;
        };
        self.cpu_cache.get(&key).is_some_and(|c| dl.is_tile_valid(key.tile, c.validated_seq))
    }

    /// Check whether a per-layer tile is valid in the CPU cache, lazily advancing `validated_seq`
    /// if no recent dirty rects on `key.layer` intersect it.
    pub fn get_valid_layer_tile(&mut self, key: LayerTileKey) -> Option<CachedLayerTile> {
        let l = usize::from(key.layer);
        let dl = self.layer_dirty_logs.get(l)?;
        let cur_seq = dl.current_seq();
        let valid = self.cpu_cache.get(&key).is_some_and(|c| dl.is_tile_valid(key.tile, c.validated_seq));
        if !valid {
            return None;
        }
        self.cpu_lru_clock = self.cpu_lru_clock.saturating_add(1);
        let tick = self.cpu_lru_clock;
        let entry = self.cpu_cache.get_mut(&key)?;
        let old_tick = entry.lru_tick;
        let is_empty = entry.rgba8.is_none();
        if entry.validated_seq < cur_seq {
            entry.validated_seq = cur_seq;
            self.stats.preserved_tiles_validated = self.stats.preserved_tiles_validated.saturating_add(1);
            #[cfg(not(target_arch = "wasm32"))]
            self.pool.set_cpu_validated_seq(key, cur_seq);
        }
        entry.lru_tick = tick;
        let cloned = entry.clone();
        if is_empty {
            self.cpu_empty_lru.remove(&(old_tick, key));
            self.cpu_empty_lru.insert((tick, key), ());
        }
        Some(cloned)
    }

    /// Return any cached tile for `key` regardless of `validated_seq` (used strictly for
    /// temporary fallback during catch-up step swaps or coarse ancestors).
    pub fn get_any_layer_tile(&self, key: LayerTileKey) -> Option<CachedLayerTile> {
        self.cpu_cache.get(&key).cloned()
    }

    /// Choose the next non-empty CPU tile to evict (oldest `lru_tick` within the lowest tier):
    /// 0. Hidden-layer non-overview tiles
    /// 1. Off-LOD / non-active-set non-overview tiles on non-active layers
    /// 2. Off-LOD / non-active-set non-overview tiles on active layer
    /// 3. Current-view prefetch/pan-ring (non-visible) non-overview tiles on non-active layers
    /// 4. Current-view prefetch/pan-ring (non-visible) non-overview tiles on active layer
    /// 5. Current-view visible non-overview tiles on non-active layers
    /// 6. Current-view visible non-overview tiles on active layer
    /// 7. Pinned overview tiles (last resort)
    fn pick_cpu_eviction_key(&self) -> Option<LayerTileKey> {
        if self.cpu_pixel_keys.is_empty() {
            return None;
        }
        let hidden = self.hidden_layers;
        let active = self.active_layer;
        let mut best: Option<(u8, u64, LayerTileKey)> = None;
        for &k in &self.cpu_pixel_keys {
            let Some(entry) = self.cpu_cache.get(&k) else {
                continue;
            };
            if entry.rgba8.is_none() {
                continue;
            }
            let tier = if self.overview_tiles.contains(&k.tile) {
                7u8
            } else if (hidden & (1u8 << k.layer)) != 0 {
                0u8
            } else if self.current_visible_tiles.contains(&k.tile) {
                if k.layer == active { 6u8 } else { 5u8 }
            } else if self.current_prefetch_tiles.contains(&k.tile) {
                if k.layer == active { 4u8 } else { 3u8 }
            } else if k.layer == active {
                2u8
            } else {
                1u8
            };
            let rank = (tier, entry.lru_tick);
            if best.is_none_or(|(best_tier, best_tick, _)| rank < (best_tier, best_tick)) {
                best = Some((tier, entry.lru_tick, k));
            }
        }
        best.map(|(_, _, k)| k)
    }

    fn insert_layer_tile(&mut self, key: LayerTileKey, mut entry: CachedLayerTile) {
        let l = usize::from(key.layer);
        if l >= LAYER_COUNT {
            return;
        }
        let has_pixels = entry.rgba8.is_some();
        if has_pixels && TILE_RGBA_BYTES > self.budget.cpu_cache_bytes {
            return;
        }
        if let Some(existing) = self.cpu_cache.get(&key)
            && entry.validated_seq < existing.validated_seq
        {
            return;
        }
        if let Some(handoff) = self.live_handoff.get(&key)
            && entry.validated_seq > handoff.seq
            && entry.pending_assets == 0
            && self.layer_dirty_logs.get(l).is_some_and(|dl| dl.is_tile_valid(key.tile, entry.validated_seq))
        {
            self.live_handoff.remove(&key);
            if let Some(pos) = self.live_handoff_lru.iter().position(|k| *k == key) {
                self.live_handoff_lru.remove(pos);
            }
        }
        if let Some(blend) = self.live_blend_handoff.get(&key)
            && entry.validated_seq >= blend.min_static_seq
            && entry.pending_assets == 0
            && self.layer_dirty_logs.get(l).is_some_and(|dl| dl.is_tile_valid(key.tile, entry.validated_seq))
        {
            self.live_blend_handoff.remove(&key);
        }

        let prev_info = self.cpu_cache.get(&key).map(|e| (e.rgba8.is_some(), e.lru_tick));
        match (prev_info, has_pixels) {
            (Some((true, _)), true) => {}
            (Some((true, _)), false) => {
                self.cpu_pixel_keys.remove(&key);
                self.cpu_bytes = self.cpu_bytes.saturating_sub(TILE_RGBA_BYTES);
                self.cpu_pixel_tiles = self.cpu_pixel_tiles.saturating_sub(1);
                self.evict_empty_meta_if_full();
                self.cpu_empty_tiles = self.cpu_empty_tiles.saturating_add(1);
            }
            (Some((false, old_tick)), true) => {
                self.cpu_empty_lru.remove(&(old_tick, key));
                self.cpu_empty_tiles = self.cpu_empty_tiles.saturating_sub(1);
                self.evict_cpu_bytes_for_one();
                self.cpu_bytes = self.cpu_bytes.saturating_add(TILE_RGBA_BYTES);
                self.cpu_pixel_tiles = self.cpu_pixel_tiles.saturating_add(1);
                self.cpu_pixel_keys.insert(key);
            }
            (Some((false, old_tick)), false) => {
                self.cpu_empty_lru.remove(&(old_tick, key));
            }
            (None, true) => {
                self.evict_cpu_bytes_for_one();
                self.cpu_bytes = self.cpu_bytes.saturating_add(TILE_RGBA_BYTES);
                self.cpu_pixel_tiles = self.cpu_pixel_tiles.saturating_add(1);
                self.cpu_pixel_keys.insert(key);
            }
            (None, false) => {
                self.evict_empty_meta_if_full();
                self.cpu_empty_tiles = self.cpu_empty_tiles.saturating_add(1);
            }
        }

        let seq = entry.validated_seq;
        self.cpu_lru_clock = self.cpu_lru_clock.saturating_add(1);
        let new_tick = self.cpu_lru_clock;
        entry.lru_tick = new_tick;
        if !has_pixels {
            self.cpu_empty_lru.insert((new_tick, key), ());
        }
        if self.cpu_cache.insert(key, entry).is_none() {
            self.inc_cpu_lod_count(key);
        }
        if !self.live_fallback_base_cache.is_empty() {
            self.live_fallback_base_cache.retain(|k, _| k.layer != key.layer);
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.pool.set_cpu_validated_seq(key, seq);
        #[cfg(target_arch = "wasm32")]
        let _ = seq;
    }

    fn evict_cpu_bytes_for_one(&mut self) {
        while self.cpu_bytes.saturating_add(TILE_RGBA_BYTES) > self.budget.cpu_cache_bytes {
            let Some(oldest) = self.pick_cpu_eviction_key() else {
                break;
            };
            if let Some(removed) = self.cpu_cache.remove(&oldest) {
                self.dec_cpu_lod_count(oldest);
                if removed.rgba8.is_some() {
                    self.cpu_pixel_keys.remove(&oldest);
                    self.cpu_bytes = self.cpu_bytes.saturating_sub(TILE_RGBA_BYTES);
                    self.cpu_pixel_tiles = self.cpu_pixel_tiles.saturating_sub(1);
                } else {
                    self.cpu_empty_lru.remove(&(removed.lru_tick, oldest));
                    self.cpu_empty_tiles = self.cpu_empty_tiles.saturating_sub(1);
                }
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.remove_cpu_validated_seq(oldest);
            }
        }
    }

    fn evict_empty_meta_if_full(&mut self) {
        while self.cpu_empty_tiles >= MAX_EMPTY_META_ENTRIES {
            let Some(((_, oldest), _)) = self.cpu_empty_lru.pop_first() else {
                break;
            };
            if let Some(removed) = self.cpu_cache.remove(&oldest) {
                self.dec_cpu_lod_count(oldest);
                if removed.rgba8.is_some() {
                    self.cpu_pixel_keys.remove(&oldest);
                    self.cpu_bytes = self.cpu_bytes.saturating_sub(TILE_RGBA_BYTES);
                    self.cpu_pixel_tiles = self.cpu_pixel_tiles.saturating_sub(1);
                } else {
                    self.cpu_empty_tiles = self.cpu_empty_tiles.saturating_sub(1);
                }
                #[cfg(not(target_arch = "wasm32"))]
                self.pool.remove_cpu_validated_seq(oldest);
            }
        }
    }

    /// Record a freshly composed non-provisional local live-brush layer tile so a rapid follow-up
    /// stroke on the same `(tile, layer)` paints onto the just-finished artwork while the static
    /// worker bakes the committed layer tile off-thread.
    pub fn record_live_layer_handoff(&mut self, key: LayerTileKey, stroke_id: StrokeId, base_seq: u64, rgba8: Arc<Vec<u8>>) {
        let l = usize::from(key.layer);
        if l >= LAYER_COUNT || rgba8.len() != TILE_RGBA_BYTES {
            return;
        }
        if self.provisional_live_tiles.get(&key) == Some(&(stroke_id, base_seq)) {
            return;
        }
        let max_entries = (self.budget.live_handoff_bytes / TILE_RGBA_BYTES).max(32);
        let full_seq = self.layer_dirty_logs.get(l).map_or(0, DirtyLog::full_invalidation_seq);
        let (world_rev, head_op) = self.scene.as_ref().map_or((0, None), |s| {
            let w = s.world();
            (w.revision, world_head_op_id(w, w.revision))
        });
        if let Some(existing) = self.live_handoff.get_mut(&key) {
            if existing.last_stroke == stroke_id {
                existing.seq = base_seq;
                existing.rgba8 = rgba8;
            } else if existing.seq >= full_seq && existing.strokes.len() < MAX_CHAINED_HANDOFF_STROKES {
                existing.pre_last = Some((existing.strokes.clone(), existing.seq, Arc::clone(&existing.rgba8)));
                existing.strokes.insert(stroke_id);
                existing.last_stroke = stroke_id;
                existing.seq = base_seq;
                existing.rgba8 = rgba8;
            } else {
                *existing = LiveHandoffEntry {
                    base_world_rev: world_rev,
                    base_head_op: head_op,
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
                key,
                LiveHandoffEntry {
                    base_world_rev: world_rev,
                    base_head_op: head_op,
                    strokes: BTreeSet::from([stroke_id]),
                    last_stroke: stroke_id,
                    seq: base_seq,
                    rgba8,
                    pre_last: None,
                },
            );
        }
        if let Some(pos) = self.live_handoff_lru.iter().position(|k| *k == key) {
            self.live_handoff_lru.remove(pos);
        }
        self.live_handoff_lru.push_back(key);
    }

    #[cfg(test)]
    fn get_live_handoff_for_next_stroke(&self, key: LayerTileKey, current_stroke_id: StrokeId) -> Option<(u64, Arc<Vec<u8>>)> {
        let entry = self.live_handoff.get(&key)?;
        let full_seq = self.layer_dirty_logs.get(usize::from(key.layer))?.full_invalidation_seq();
        if entry.strokes.contains(&current_stroke_id) || entry.seq < full_seq {
            return None;
        }
        Some((entry.seq, Arc::clone(&entry.rgba8)))
    }

    fn get_live_handoff_for_stroke(
        &self,
        key: LayerTileKey,
        current_stroke_id: Option<StrokeId>,
        scene: &WorldSceneIndex,
    ) -> Option<(u64, Arc<Vec<u8>>, bool)> {
        let entry = self.live_handoff.get(&key)?;
        let full_seq = self.layer_dirty_logs.get(usize::from(key.layer))?.full_invalidation_seq();
        if entry.seq < full_seq {
            return None;
        }
        if let Some(sid) = current_stroke_id {
            if entry.last_stroke == sid {
                let (pre_strokes, pre_seq, pre_rgba8) = entry.pre_last.as_ref()?;
                if *pre_seq < full_seq {
                    return None;
                }
                let exact = self.is_handoff_chain_exact(key, scene, entry.base_world_rev, entry.base_head_op, pre_strokes);
                return Some((*pre_seq, Arc::clone(pre_rgba8), exact));
            }
            if entry.strokes.contains(&sid) {
                return None;
            }
        }
        let exact = self.is_handoff_chain_exact(key, scene, entry.base_world_rev, entry.base_head_op, &entry.strokes);
        Some((entry.seq, Arc::clone(&entry.rgba8), exact))
    }

    /// Return a causally exact post-stroke local-brush handoff RGBA8 for `key` when `live_handoff`
    /// matches the committed edit(s) on `key` (`LS-03`).
    pub fn get_exact_live_layer_handoff(&self, key: LayerTileKey) -> Option<Arc<Vec<u8>>> {
        let scene = self.scene.as_ref()?;
        let entry = self.live_handoff.get(&key)?;
        let full_seq = self.layer_dirty_logs.get(usize::from(key.layer))?.full_invalidation_seq();
        if entry.seq < full_seq {
            return None;
        }
        self.is_handoff_chain_exact(key, scene, entry.base_world_rev, entry.base_head_op, &entry.strokes).then(|| Arc::clone(&entry.rgba8))
    }

    fn cpu_cache_has_lod_layer(&self, lod: u8, layer: u8) -> bool {
        self.has_cpu_cached_layer_lod(layer, lod)
    }

    fn collect_cpu_fallback_for_lod(&self, key: LayerTileKey, f_lod: u8, max_quads: usize) -> Option<FallbackCandidate> {
        if !self.cpu_cache_has_lod_layer(f_lod, key.layer) {
            return None;
        }
        let dl = self.layer_dirty_logs.get(usize::from(key.layer))?;
        let quads = fallback_quads(key.tile, f_lod, max_quads);
        if quads.is_empty() {
            return None;
        }
        let mut found = Vec::with_capacity(quads.len());
        let mut all_valid = true;
        let mut min_seq = u64::MAX;
        for (fkey, _, _) in &quads {
            let flkey = LayerTileKey::new(*fkey, key.layer);
            if let Some(cached) = self.cpu_cache.get(&flkey) {
                if !dl.is_tile_valid(*fkey, cached.validated_seq) {
                    all_valid = false;
                }
                min_seq = min_seq.min(cached.validated_seq);
                found.push((*fkey, cached.rgba8.clone()));
            }
        }
        if found.is_empty() {
            return None;
        }
        let full = found.len() == quads.len();
        Some(FallbackCandidate { valid: full && all_valid, full, min_seq, lod: f_lod, sources: found })
    }

    fn find_fallback_candidate(&self, key: LayerTileKey) -> Option<FallbackCandidate> {
        let mut best_sources: Option<FallbackCandidate> = None;
        if !self.cpu_cache.is_empty() {
            let target_lod = key.tile.lod;
            let rank_of = |c: &FallbackCandidate| (c.valid, c.full, c.lod < target_lod, std::cmp::Reverse(c.lod.abs_diff(target_lod)), c.min_seq);
            // LS-01: search valid full finer children (`lod - 1`, `lod - 2`) BEFORE coarse
            // ancestors (`lod + 1..=lod + 4`) so GPU-only `CompleteMip` tiles zoomed out from
            // finer LODs synthesize a sharp 260×260 base at 0 ms instead of a 16×16 OverviewPin.
            for (delta, max_q) in [(1u8, 16usize), (2u8, 64usize)] {
                let Some(child_lod) = target_lod.checked_sub(delta) else {
                    break;
                };
                let Some(cand) = self.collect_cpu_fallback_for_lod(key, child_lod, max_q) else {
                    continue;
                };
                if !cand.full {
                    continue;
                }
                let better = best_sources.as_ref().is_none_or(|b| rank_of(&cand) > rank_of(b));
                if better {
                    let is_valid = cand.valid;
                    best_sources = Some(cand);
                    if is_valid {
                        return best_sources;
                    }
                }
            }
            let max_f_lod = target_lod.saturating_add(MAX_CPU_FALLBACK_LOD_DELTA).min(MAX_TILE_LOD);
            for f_lod in target_lod.saturating_add(1)..=max_f_lod {
                let Some(cand) = self.collect_cpu_fallback_for_lod(key, f_lod, 4) else {
                    continue;
                };
                let better = best_sources.as_ref().is_none_or(|b| rank_of(&cand) > rank_of(b));
                if better {
                    let is_valid = cand.valid;
                    best_sources = Some(cand);
                    if is_valid {
                        return best_sources;
                    }
                }
            }
        }
        best_sources
    }

    /// Synthesize a temporary isolated transparent premultiplied `260×260` RGBA8 base for `key`
    /// by sampling ONLY Layer `key.layer`'s freshest cached finer children or coarse ancestor.
    /// Starts from transparent `[0, 0, 0, 0]` (never opaque white) and returns `None` if all
    /// sampled pixels are transparent.
    pub fn synthesize_layer_fallback_rgba8(&self, key: LayerTileKey) -> Option<Arc<Vec<u8>>> {
        self.synthesize_layer_fallback_rgba8_with_lod(key).map(|(_, rgba)| rgba)
    }

    fn synthesize_layer_fallback_rgba8_with_lod(&self, key: LayerTileKey) -> Option<(u8, Arc<Vec<u8>>)> {
        let FallbackCandidate { lod: src_lod, sources, .. } = self.find_fallback_candidate(key)?;
        if sources.is_empty() || sources.iter().all(|(_, buf)| buf.is_none()) {
            return None;
        }
        let tile = key.tile;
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
        let mut out = vec![0u8; TILE_RGBA_BYTES];
        let mut any_nonzero = false;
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
                let Some((src_key, src_opt)) = chosen else {
                    continue;
                };
                let Some(src_rgba) = src_opt.as_deref() else {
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
                        None => [0.0; 4],
                    }
                };
                let p00 = sample(x0, y0);
                let p10 = sample(x1, y0);
                let p01 = sample(x0, y1);
                let p11 = sample(x1, y1);
                let a = (p00[3] * w00 + p10[3] * w10 + p01[3] * w01 + p11[3] * w11).round().clamp(0.0, 255.0) as u8;
                if a == 0 {
                    continue;
                }
                let r = ((p00[0] * w00 + p10[0] * w10 + p01[0] * w01 + p11[0] * w11).round().clamp(0.0, 255.0) as u8).min(a);
                let g = ((p00[1] * w00 + p10[1] * w10 + p01[1] * w01 + p11[1] * w11).round().clamp(0.0, 255.0) as u8).min(a);
                let b = ((p00[2] * w00 + p10[2] * w10 + p01[2] * w01 + p11[2] * w11).round().clamp(0.0, 255.0) as u8).min(a);
                let dst_off = row_off + px * 4;
                if let Some(dst) = out.get_mut(dst_off..dst_off + 4) {
                    dst.copy_from_slice(&[r, g, b, a]);
                    any_nonzero = true;
                }
            }
        }
        any_nonzero.then(|| (src_lod, Arc::new(out)))
    }

    fn touch_dynamic_lru(&mut self, key: LayerTileKey) {
        if let Some(pos) = self.dynamic_lru.iter().position(|k| *k == key) {
            self.dynamic_lru.remove(pos);
        }
        self.dynamic_lru.push_back(key);
    }

    fn insert_dynamic_layer_tile(&mut self, key: LayerTileKey, entry: CachedDynamicLayerTile) {
        let l = usize::from(key.layer);
        if l >= LAYER_COUNT {
            return;
        }
        let has_pixels = entry.rgba8.is_some();
        if has_pixels && TILE_RGBA_BYTES > self.budget.dynamic_tile_cache_bytes {
            return;
        }
        if let Some(existing) = self.dynamic_cache.get(&key)
            && self.layer_dirty_logs.get(l).is_some_and(|dl| dl.is_tile_valid(key.tile, existing.validated_seq))
            && entry.request_gen < existing.request_gen
        {
            return;
        }
        let prev_has_pixels = self.dynamic_cache.get(&key).map(|e| e.rgba8.is_some());
        match (prev_has_pixels, has_pixels) {
            (Some(true), false) => {
                self.dynamic_bytes = self.dynamic_bytes.saturating_sub(TILE_RGBA_BYTES);
            }
            (Some(false), true) | (None, true) => {
                while self.dynamic_bytes.saturating_add(TILE_RGBA_BYTES) > self.budget.dynamic_tile_cache_bytes {
                    let Some(oldest) = self.dynamic_lru.pop_front() else {
                        break;
                    };
                    if let Some(rem) = self.dynamic_cache.remove(&oldest)
                        && rem.rgba8.is_some()
                    {
                        self.dynamic_bytes = self.dynamic_bytes.saturating_sub(TILE_RGBA_BYTES);
                    }
                }
                self.dynamic_bytes = self.dynamic_bytes.saturating_add(TILE_RGBA_BYTES);
            }
            _ => {}
        }
        self.dynamic_cache.insert(key, entry);
        self.touch_dynamic_lru(key);
    }

    pub fn get_valid_dynamic_layer_tile(&mut self, key: LayerTileKey, dynamic_sig: u64) -> Option<CachedDynamicLayerTile> {
        let dl = self.layer_dirty_logs.get(usize::from(key.layer))?;
        let cur_seq = dl.current_seq();
        let valid = self.dynamic_cache.get(&key).is_some_and(|c| c.dynamic_sig == dynamic_sig && dl.is_tile_valid(key.tile, c.validated_seq));
        if !valid {
            return None;
        }
        let out = {
            let entry = self.dynamic_cache.get_mut(&key)?;
            if entry.validated_seq < cur_seq {
                entry.validated_seq = cur_seq;
            }
            entry.clone()
        };
        self.touch_dynamic_lru(key);
        Some(out)
    }

    pub fn get_any_valid_dynamic_layer_tile(&mut self, key: LayerTileKey) -> Option<CachedDynamicLayerTile> {
        let dl = self.layer_dirty_logs.get(usize::from(key.layer))?;
        let valid = self.dynamic_cache.get(&key).is_some_and(|c| dl.is_tile_valid(key.tile, c.validated_seq));
        if !valid {
            return None;
        }
        let out = self.dynamic_cache.get(&key).cloned();
        if out.is_some() {
            self.touch_dynamic_lru(key);
        }
        out
    }

    pub fn record_dynamic_layer_tile(&mut self, key: LayerTileKey, dynamic_sig: u64, rgba8: Option<Arc<Vec<u8>>>, pending_assets: usize) {
        if usize::from(key.layer) >= LAYER_COUNT {
            return;
        }
        self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
        let entry =
            CachedDynamicLayerTile { rgba8, validated_seq: self.layer_edit_seq(key.layer), dynamic_sig, request_gen: self.dynamic_req_gen, pending_assets };
        self.insert_dynamic_layer_tile(key, entry);
    }

    fn layer_tile_has_animated_media(scene: &WorldSceneIndex, key: LayerTileKey) -> bool {
        let world = scene.world();
        for id in scene.query_world_rect_media(key.tile.physical_rect()) {
            if let Some(m) = world.media.get(&id)
                && m.visible
                && m.media.layer == key.layer
                && m.media.frames.len() > 1
            {
                return true;
            }
        }
        false
    }

    /// Schedule bounded asynchronous per-layer dynamic tile recomposition (animated media and/or
    /// peer previews on Layer `L`), leaving all other layers `j != L` completely untouched.
    pub fn schedule_dynamic_layer_tiles(&mut self, active: BTreeSet<LayerTileKey>, jobs: &[(LayerTileKey, u64, u64)], previews: &[SharedStroke]) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.set_active_dynamic_tiles(active);
            if jobs.is_empty() {
                return;
            }
            let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
                return;
            };
            let sg = self.scope_gen.load(Ordering::Acquire);
            let vg = self.view_gen.load(Ordering::Acquire);
            let shared_previews: Arc<[SharedStroke]> = Arc::from(previews);
            let mut batch = Vec::with_capacity(jobs.len());
            for (rank, &(key, dynamic_sig, elapsed_ms)) in jobs.iter().enumerate() {
                if usize::from(key.layer) >= LAYER_COUNT || (self.hidden_layers & (1u8 << key.layer)) != 0 {
                    continue;
                }
                if self.get_valid_dynamic_layer_tile(key, dynamic_sig).is_some_and(|c| c.pending_assets == 0) {
                    continue;
                }
                let cur_seq = self.layer_edit_seq(key.layer);
                let fast_static_base = if !Self::layer_tile_has_animated_media(&scene, key) {
                    if let Some(hit) = self.get_valid_layer_tile(key)
                        && hit.pending_assets == 0
                    {
                        Some(hit.rgba8)
                    } else if !scene.layer_tile_has_content(key) {
                        Some(None)
                    } else {
                        None
                    }
                } else {
                    None
                };
                self.dynamic_req_gen = self.dynamic_req_gen.saturating_add(1);
                let rgen = self.dynamic_req_gen;
                batch.push(pool::TileJob {
                    priority: pool::JobPriority::AnimatedMedia(rank as u128),
                    key,
                    scope_gen: sg,
                    view_gen: vg,
                    validated_seq: cur_seq,
                    scene: Arc::clone(&scene),
                    cancel: Arc::new(AtomicBool::new(false)),
                    kind: pool::JobKind::DynamicLayer { elapsed_ms, dynamic_sig, request_gen: rgen, previews: Arc::clone(&shared_previews), fast_static_base },
                });
            }
            self.pool.enqueue_batch(batch);
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = active;
            let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
                return;
            };
            let sg = self.scope_gen.load(Ordering::Acquire);
            let mut done = 0usize;
            for &(key, dynamic_sig, elapsed_ms) in jobs {
                if done >= 2 {
                    break;
                }
                if usize::from(key.layer) >= LAYER_COUNT || (self.hidden_layers & (1u8 << key.layer)) != 0 {
                    continue;
                }
                if self.get_valid_dynamic_layer_tile(key, dynamic_sig).is_some_and(|c| c.pending_assets == 0) {
                    continue;
                }
                let cur_seq = self.layer_edit_seq(key.layer);
                let patch_lookup =
                    |hash: AssetHash, role: PatchAssetRole| Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role));
                let params = LayerTileComposeParams {
                    index: &scene,
                    key,
                    scope_gen: sg,
                    validated_seq: cur_seq,
                    elapsed_ms,
                    previews,
                    live_brush: None,
                    live_blend: None,
                    patch_assets: Some(&patch_lookup),
                    allow_parallel_brush: false,
                    cancel: None,
                };
                let query = scene.query_tile_layer(key.tile, key.layer);
                match compose_world_layer_tile_with_checkpoints(
                    &params,
                    &query,
                    Some(LayerTileCheckpointCtx { store: &self.checkpoints, is_review: false }),
                    &mut |frame| Ok(self.media_wasm.get(&frame.hash)),
                ) {
                    Ok(composed) => {
                        self.record_dynamic_layer_tile(key, dynamic_sig, composed.rgba8.map(Arc::new), composed.pending_assets.len());
                        done += 1;
                    }
                    Err(_) => {
                        self.compose_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Drain completed background static AND dynamic per-layer tiles into their fenced CPU caches.
    /// Returns newly ready static `(LayerTileKey, CachedLayerTile)` (enabling O(depth) upward GPU
    /// mip propagation on upload).
    pub fn poll_completed(&mut self) -> Vec<(LayerTileKey, CachedLayerTile)> {
        #[cfg(not(target_arch = "wasm32"))]
        let mut ready = Vec::new();
        #[cfg(target_arch = "wasm32")]
        let ready = Vec::new();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let cur_sg = self.scope_gen.load(Ordering::Acquire);
            for done in self.pool.drain_completed() {
                let l = usize::from(done.key.layer);
                let Some(dl) = self.layer_dirty_logs.get(l) else {
                    continue;
                };
                if !self.pool.should_accept_completed(&done, cur_sg, dl) {
                    continue;
                }
                if let Some((dynamic_sig, request_gen)) = done.dynamic_sig {
                    let cached = CachedDynamicLayerTile {
                        rgba8: done.rgba8,
                        validated_seq: done.validated_seq,
                        dynamic_sig,
                        request_gen,
                        pending_assets: done.pending_assets,
                    };
                    self.insert_dynamic_layer_tile(done.key, cached);
                    continue;
                }
                if done.from_disk {
                    self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                }
                let is_exact_current = dl.is_tile_valid(done.key.tile, done.validated_seq);
                let cached = CachedLayerTile {
                    rgba8: done.rgba8,
                    validated_seq: done.validated_seq,
                    pending_assets: done.pending_assets,
                    rendered_objects: done.rendered_objects,
                    lru_tick: 0,
                };
                self.insert_layer_tile(done.key, cached.clone());
                if is_exact_current {
                    ready.push((done.key, cached));
                } else if done.near_current
                    && !matches!(done.priority, pool::JobPriority::OverviewPin(_) | pool::JobPriority::Prefetch(_))
                    && let Some(scene) = self.scene.as_ref().map(Arc::clone)
                {
                    let cur_seq = self.layer_edit_seq(done.key.layer);
                    if !self.pool.is_tile_compose_exhausted(done.key, cur_seq) {
                        self.pool.schedule_followup_static_tile(
                            done.key,
                            done.priority,
                            (cur_sg, self.view_gen.load(Ordering::Acquire)),
                            cur_seq,
                            scene,
                            self.is_review_scope(),
                        );
                    }
                }
            }
        }
        ready
    }

    fn ordered_populated_layers(&self, scene: &WorldSceneIndex, visible_layer_mask: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(LAYER_COUNT);
        let active = self.active_layer;
        if usize::from(active) < LAYER_COUNT && (visible_layer_mask & (1u8 << active)) != 0 && scene.layer_object_count(active) > 0 {
            out.push(active);
        }
        for &layer_id in scene.layer_order().iter().rev() {
            if layer_id == active {
                continue;
            }
            if usize::from(layer_id) < LAYER_COUNT && (visible_layer_mask & (1u8 << layer_id)) != 0 && scene.layer_object_count(layer_id) > 0 {
                out.push(layer_id);
            }
        }
        out
    }

    /// Collect exact `2:1` dyadic descendants of `ancestor` at `target_lod` (bounded to `1..=max_steps`
    /// steps, i.e. at most `4^3 = 64` tiles). Returns `None` across `1.5625x` depth boundaries.
    fn dyadic_descendants_at_lod(ancestor: TileKey, target_lod: u8, max_steps: u8) -> Option<Vec<TileKey>> {
        let steps = ancestor.lod.checked_sub(target_lod)?;
        if steps == 0 || steps > max_steps {
            return None;
        }
        let mut cur = vec![ancestor];
        for _ in 0..steps {
            let mut next = Vec::with_capacity(cur.len().saturating_mul(4));
            for t in cur {
                let kids = t.dyadic_children()?;
                next.extend_from_slice(&kids);
            }
            cur = next;
        }
        Some(cur)
    }

    /// Return `true` when an `OverviewPin` or coarse prefetch ancestor within `delta = 1..=3`
    /// should defer to `TRL-09-A` GPU mip synthesis instead of preemptively CPU-baking coarse
    /// tiles (`EW-10`: defers `delta = 1..=3` ONLY when already `gpu_satisfied` or every populated
    /// `target_lod` dyadic descendant on `okey.layer` is visible or `gpu_satisfied`).
    fn should_defer_overview_for_gpu_mip(scene: &WorldSceneIndex, okey: LayerTileKey, req: &ScheduleViewRequest<'_>, visible_set: &BTreeSet<TileKey>) -> bool {
        const MAX_MIP_DEFER_DEPTH: u8 = 3;
        if req.gpu_satisfied.contains(&okey) {
            return true;
        }
        if visible_set.contains(&okey.tile) {
            return false;
        }
        if okey.tile.lod > req.target_lod
            && okey.tile.lod <= req.target_lod.saturating_add(MAX_MIP_DEFER_DEPTH)
            && let Some(desc) = Self::dyadic_descendants_at_lod(okey.tile, req.target_lod, MAX_MIP_DEFER_DEPTH)
            && desc.iter().all(|&d| {
                let dkey = LayerTileKey::new(d, okey.layer);
                visible_set.contains(&d) || req.gpu_satisfied.contains(&dkey) || !scene.layer_tile_has_content(dkey)
            })
        {
            return true;
        }
        false
    }

    fn collect_prefetch_tiles(
        req: &ScheduleViewRequest<'_>,
        overview_spatial: &BTreeSet<TileKey>,
        visible_set: &BTreeSet<TileKey>,
    ) -> (Vec<TileKey>, Vec<TileKey>) {
        let mut pan_ring = Vec::new();
        let mut coarse_prefetch = Vec::new();
        if !req.allow_prefetch {
            return (pan_ring, coarse_prefetch);
        }
        let Ok(rect) = viewport_world_rect(req.view) else {
            return (pan_ring, coarse_prefetch);
        };
        let (tx0, tx1, ty0, ty1) = tile_bounds_for_rect(rect, req.target_lod);
        for ty in (ty0 - 1)..=(ty1 + 1) {
            for tx in (tx0 - 1)..=(tx1 + 1) {
                if tx >= tx0 && tx <= tx1 && ty >= ty0 && ty <= ty1 {
                    continue;
                }
                pan_ring.push(TileKey { lod: req.target_lod, tx, ty });
            }
        }
        let mut coarse_added = 0usize;
        for delta in [1u8, 2u8] {
            let Some(c_lod) = req.target_lod.checked_add(delta).filter(|&l| l <= MAX_TILE_LOD) else {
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
                    // TRL-09-A / EW-10: defer CPU coarse parent prefetch ONLY when all `target_lod`
                    // dyadic descendants of `k` are already visible (offscreen siblings keep
                    // intermediate `LOD 93..96` prefetch active; cross-depth 1.5625x boundaries
                    // return `None` and keep coarse prefetch intact).
                    if Self::dyadic_descendants_at_lod(k, req.target_lod, 2).is_some_and(|desc| desc.iter().all(|c| visible_set.contains(c))) {
                        continue;
                    }
                    if !overview_spatial.contains(&k) {
                        coarse_prefetch.push(k);
                        coarse_added += 1;
                    }
                }
            }
        }
        (pan_ring, coarse_prefetch)
    }

    fn cached_layer_tile_has_content(
        &self,
        scene: &WorldSceneIndex,
        content_cache: &mut BTreeMap<LayerTileKey, bool>,
        key: LayerTileKey,
        #[cfg(test)] query_count: &mut usize,
    ) -> bool {
        if let Some(&hit) = content_cache.get(&key) {
            return hit;
        }
        let has = if let Some(cached) = self.cpu_cache.get(&key)
            && self.layer_dirty_logs.get(usize::from(key.layer)).is_some_and(|dl| dl.is_tile_valid(key.tile, cached.validated_seq))
        {
            if cached.rgba8.is_none() && cached.pending_assets == 0 {
                false
            } else if cached.rgba8.is_some() && cached.rendered_objects > 0 {
                true
            } else {
                #[cfg(test)]
                {
                    *query_count = query_count.saturating_add(1);
                }
                self.memoized_layer_tile_has_content(scene, key)
            }
        } else {
            #[cfg(test)]
            {
                *query_count = query_count.saturating_add(1);
            }
            self.memoized_layer_tile_has_content(scene, key)
        };
        content_cache.insert(key, has);
        has
    }

    fn collect_cold_coarse_layers(
        &mut self,
        scene: &WorldSceneIndex,
        req: &ScheduleViewRequest<'_>,
        effective_mask: u8,
        visible_set: &BTreeSet<TileKey>,
        content_cache: &mut BTreeMap<LayerTileKey, bool>,
        #[cfg(test)] query_count: &mut usize,
    ) -> BTreeMap<LayerTileKey, bool> {
        let mut cold_coarse: BTreeMap<LayerTileKey, bool> = BTreeMap::new();
        if req.missing_no_fallback.is_empty() || req.target_lod.saturating_add(2) > MAX_TILE_LOD {
            return cold_coarse;
        }
        let coarse_lod = req.target_lod.saturating_add(2);
        for &vis_key in req.missing_no_fallback {
            if usize::from(vis_key.layer) >= LAYER_COUNT
                || (effective_mask & (1u8 << vis_key.layer)) == 0
                || req.gpu_satisfied.contains(&vis_key)
                || !self.cached_layer_tile_has_content(
                    scene,
                    content_cache,
                    vis_key,
                    #[cfg(test)]
                    query_count,
                )
            {
                continue;
            }
            let has_stale_same_lod = req.stale_same_lod.contains(&vis_key) || self.cpu_cache.contains_key(&vis_key);
            for (ckey, _, _) in fallback_quads(vis_key.tile, coarse_lod, 4) {
                let clkey = LayerTileKey::new(ckey, vis_key.layer);
                if req.gpu_satisfied.contains(&clkey)
                    || !self.cached_layer_tile_has_content(
                        scene,
                        content_cache,
                        clkey,
                        #[cfg(test)]
                        query_count,
                    )
                    || self.get_valid_layer_tile(clkey).is_some()
                {
                    continue;
                }
                // TRL-09-A: when all populated `target_lod` dyadic descendants of `ckey` on this
                // layer are already visible (being baked right now), let GPU mip synthesis build
                // `ckey` instead of preemptively baking a `ColdCoarse` CPU tile.
                if let Some(desc) = Self::dyadic_descendants_at_lod(ckey, req.target_lod, 2)
                    && desc.iter().all(|&d| {
                        visible_set.contains(&d)
                            || !self.cached_layer_tile_has_content(
                                scene,
                                content_cache,
                                LayerTileKey::new(d, vis_key.layer),
                                #[cfg(test)]
                                query_count,
                            )
                    })
                {
                    continue;
                }
                let urgent = cold_coarse.entry(clkey).or_insert(false);
                if !has_stale_same_lod {
                    *urgent = true;
                }
            }
        }
        cold_coarse
    }

    fn build_schedule_active_set(
        &self,
        scene: &WorldSceneIndex,
        req: &ScheduleViewRequest<'_>,
        plan: &ScheduledLayerPlan<'_>,
        content_cache: &mut BTreeMap<LayerTileKey, bool>,
        #[cfg(test)] query_count: &mut usize,
    ) -> BTreeSet<LayerTileKey> {
        let mut active_set: BTreeSet<LayerTileKey> = BTreeSet::new();
        for &ckey in plan.cold_coarse.keys() {
            if !req.gpu_satisfied.contains(&ckey) {
                active_set.insert(ckey);
            }
        }
        for &tile in req.visible_tiles {
            for &layer in plan.ordered_layers {
                let lkey = LayerTileKey::new(tile, layer);
                if !req.gpu_satisfied.contains(&lkey)
                    && self.cached_layer_tile_has_content(
                        scene,
                        content_cache,
                        lkey,
                        #[cfg(test)]
                        query_count,
                    )
                {
                    active_set.insert(lkey);
                }
            }
        }
        for &okey in plan.overview_layer_keys {
            if !req.gpu_satisfied.contains(&okey) {
                active_set.insert(okey);
            }
        }
        if req.allow_prefetch {
            for &tile in plan.coarse_prefetch {
                for &layer in plan.ordered_layers {
                    let lkey = LayerTileKey::new(tile, layer);
                    if !req.gpu_satisfied.contains(&lkey)
                        && !Self::should_defer_overview_for_gpu_mip(scene, lkey, req, &self.current_visible_tiles)
                        && self.cached_layer_tile_has_content(
                            scene,
                            content_cache,
                            lkey,
                            #[cfg(test)]
                            query_count,
                        )
                    {
                        active_set.insert(lkey);
                    }
                }
            }
            for &tile in plan.pan_ring {
                for &layer in plan.ordered_layers {
                    let lkey = LayerTileKey::new(tile, layer);
                    if !req.gpu_satisfied.contains(&lkey)
                        && self.cached_layer_tile_has_content(
                            scene,
                            content_cache,
                            lkey,
                            #[cfg(test)]
                            query_count,
                        )
                    {
                        active_set.insert(lkey);
                    }
                }
            }
        }
        active_set
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn make_static_layer_job(
        &self,
        scene: &Arc<WorldSceneIndex>,
        key: LayerTileKey,
        priority: pool::JobPriority,
        scope_gen: u64,
        view_gen: u64,
    ) -> pool::TileJob {
        pool::TileJob {
            priority,
            key,
            scope_gen,
            view_gen,
            validated_seq: self.layer_edit_seq(key.layer),
            scene: Arc::clone(scene),
            cancel: Arc::new(AtomicBool::new(false)),
            kind: pool::JobKind::StaticLayer { is_review: self.is_review_scope() },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn enqueue_overview_pin_jobs(
        &mut self,
        scene: &Arc<WorldSceneIndex>,
        req: &ScheduleViewRequest<'_>,
        plan: &ScheduledLayerPlan<'_>,
        gens: (u64, u64),
        exhausted_seqs: &BTreeMap<LayerTileKey, u64>,
    ) -> Vec<pool::TileJob> {
        let (sg, vg) = gens;
        let cpu_slot_cap = self.budget.cpu_cache_bytes / TILE_RGBA_BYTES;
        // Prioritize OverviewPin coarsest-first & radially from view center, capped strictly to
        // CPU cache headroom beyond visible tiles so overview pins never self-evict visible tiles.
        let mut visible_cached = 0usize;
        for &tile in &self.current_visible_tiles {
            if self.overview_tiles.contains(&tile) {
                continue;
            }
            for l in 0..LAYER_COUNT {
                if self.cpu_cache.get(&LayerTileKey::new(tile, l as u8)).is_some_and(|c| c.rgba8.is_some()) {
                    visible_cached = visible_cached.saturating_add(1);
                }
            }
        }
        let overview_slot_budget = cpu_slot_cap.saturating_sub(visible_cached);
        let center = self.overview_center_world;
        let mut layer_rank = [LAYER_COUNT; LAYER_COUNT];
        for (pos, &layer) in plan.ordered_layers.iter().enumerate() {
            if let Some(slot) = layer_rank.get_mut(usize::from(layer)) {
                *slot = pos;
            }
        }
        let mut ordered_overview: Vec<LayerTileKey> = plan.overview_layer_keys.iter().copied().collect();
        ordered_overview.sort_unstable_by_key(|k| {
            let lr = layer_rank.get(usize::from(k.layer)).copied().unwrap_or(LAYER_COUNT);
            (
                std::cmp::Reverse(k.tile.lod),
                tile_radial_dist2(k.tile, center),
                k.tile.tx.unsigned_abs().saturating_add(k.tile.ty.unsigned_abs()),
                k.tile.tx,
                k.tile.ty,
                lr,
                k.layer,
            )
        });
        let mut jobs = Vec::new();
        let mut overview_slots_claimed = 0usize;
        let mut ov_rank = 0u128;
        for okey in ordered_overview {
            if overview_slots_claimed >= overview_slot_budget {
                break;
            }
            if req.gpu_satisfied.contains(&okey) {
                if self.cpu_cache.get(&okey).is_some_and(|c| c.rgba8.is_some()) {
                    overview_slots_claimed = overview_slots_claimed.saturating_add(1);
                }
                continue;
            }
            if let Some(cached) = self.get_valid_layer_tile(okey) {
                if cached.rgba8.is_some() {
                    overview_slots_claimed = overview_slots_claimed.saturating_add(1);
                }
                continue;
            }
            let cur_seq = self.layer_edit_seq(okey.layer);
            if exhausted_seqs.get(&okey).is_some_and(|&eseq| eseq >= cur_seq) {
                continue;
            }
            jobs.push(self.make_static_layer_job(scene, okey, pool::JobPriority::OverviewPin(ov_rank), sg, vg));
            ov_rank += 1;
            overview_slots_claimed = overview_slots_claimed.saturating_add(1);
        }
        jobs
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[allow(clippy::too_many_arguments)]
    fn enqueue_scheduled_layer_jobs(
        &mut self,
        scene: &Arc<WorldSceneIndex>,
        req: &ScheduleViewRequest<'_>,
        plan: &ScheduledLayerPlan<'_>,
        gens: (u64, u64),
        active_set: BTreeSet<LayerTileKey>,
        content_cache: &mut BTreeMap<LayerTileKey, bool>,
        #[cfg(test)] query_count: &mut usize,
    ) {
        let (sg, vg) = gens;
        let exhausted_seqs = self.pool.exhausted_compose_seqs();
        let is_exhausted = |key: LayerTileKey, seq: u64| exhausted_seqs.get(&key).is_some_and(|&eseq| eseq >= seq);
        let mut batch: Vec<pool::TileJob> = Vec::new();

        for (rank, (&ckey, &is_truly_cold)) in plan.cold_coarse.iter().enumerate() {
            if is_exhausted(ckey, self.layer_edit_seq(ckey.layer)) {
                continue;
            }
            let priority = if is_truly_cold { pool::JobPriority::ColdCoarse(rank as u128) } else { pool::JobPriority::DeferredCoarse(rank as u128) };
            batch.push(self.make_static_layer_job(scene, ckey, priority, sg, vg));
        }

        // Tile-major ordering across visible tiles ensures all layers for center tiles complete
        // together before outer edge tiles and prevents `MAX_QUEUED_JOBS` from starving upper layers.
        // Only elevate `active_layer` across ALL visible tiles when an active live edit is in
        // progress; while idle/browsing/panning, keep unified tile-major priority across layers
        // (active layer first within each tile via `plan.ordered_layers`) so lower layers never
        // starve behind off-center active-layer ink tiles (`GPU-AUD-03A`).
        let prioritize_active_across_tiles = !self.active_stroke_tiles.is_empty()
            || self.active_local_stroke.is_some_and(|(layer, sid)| layer == self.active_layer && !scene.world().strokes.contains_key(&sid));
        let mut missing_visible_count = 0usize;
        let mut active_rank = 0u128;
        let mut other_rank = 0u128;
        for &tile in req.visible_tiles {
            for &layer in plan.ordered_layers {
                let lkey = LayerTileKey::new(tile, layer);
                let cur_seq = self.layer_edit_seq(layer);
                if req.gpu_satisfied.contains(&lkey)
                    || self.get_valid_layer_tile(lkey).is_some()
                    || !self.cached_layer_tile_has_content(
                        scene,
                        content_cache,
                        lkey,
                        #[cfg(test)]
                        query_count,
                    )
                    || is_exhausted(lkey, cur_seq)
                {
                    continue;
                }
                missing_visible_count += 1;
                let priority = if !prioritize_active_across_tiles {
                    let r = other_rank;
                    other_rank += 1;
                    pool::JobPriority::VisibleOtherLayer(r)
                } else if layer == self.active_layer {
                    let r = active_rank;
                    active_rank += 1;
                    pool::JobPriority::VisibleActiveLayer(r)
                } else {
                    let r = other_rank;
                    other_rank += 1;
                    pool::JobPriority::VisibleOtherLayer(r)
                };
                batch.push(self.make_static_layer_job(scene, lkey, priority, sg, vg));
            }
        }

        let cpu_slot_cap = self.budget.cpu_cache_bytes / TILE_RGBA_BYTES;
        // LS-02: gate OverviewPin jobs on `missing_visible_count == 0` (matching Prefetch) so
        // coarse `target_lod + 4` overview jobs never race active visible tile rebuilds on workers.
        if missing_visible_count == 0 && req.allow_prefetch && !plan.overview_layer_keys.is_empty() {
            batch.extend(self.enqueue_overview_pin_jobs(scene, req, plan, gens, &exhausted_seqs));
        }

        if missing_visible_count == 0 && req.allow_prefetch {
            // Cap prefetch enqueues strictly to available `cpu_cache` headroom beyond protected
            // overview + visible pixel tiles so idle prefetch converges without self-evicting.
            let mut protected_keys: BTreeSet<LayerTileKey> = BTreeSet::new();
            for &tile in self.overview_tiles.iter().chain(self.current_visible_tiles.iter()) {
                for l in 0..LAYER_COUNT {
                    let k = LayerTileKey::new(tile, l as u8);
                    if self.cpu_cache.get(&k).is_some_and(|c| c.rgba8.is_some()) {
                        protected_keys.insert(k);
                    }
                }
            }
            for &okey in plan.overview_layer_keys {
                if !req.gpu_satisfied.contains(&okey) {
                    protected_keys.insert(okey);
                }
            }
            let prefetch_slot_budget = cpu_slot_cap.saturating_sub(protected_keys.len());
            let mut prefetch_slots_claimed = 0usize;
            let mut pf_rank = 0u128;
            let coarse_len = plan.coarse_prefetch.len();
            'prefetch: for (idx, &tile) in plan.coarse_prefetch.iter().chain(plan.pan_ring.iter()).enumerate() {
                let is_coarse_prefetch = idx < coarse_len;
                for &layer in plan.ordered_layers {
                    if prefetch_slots_claimed >= prefetch_slot_budget {
                        break 'prefetch;
                    }
                    let pkey = LayerTileKey::new(tile, layer);
                    if protected_keys.contains(&pkey) || req.gpu_satisfied.contains(&pkey) {
                        continue;
                    }
                    if is_coarse_prefetch && Self::should_defer_overview_for_gpu_mip(scene, pkey, req, &self.current_visible_tiles) {
                        continue;
                    }
                    if let Some(cached) = self.get_valid_layer_tile(pkey) {
                        if cached.rgba8.is_some() {
                            prefetch_slots_claimed = prefetch_slots_claimed.saturating_add(1);
                        }
                        continue;
                    }
                    let cur_seq = self.layer_edit_seq(layer);
                    if !self.cached_layer_tile_has_content(
                        scene,
                        content_cache,
                        pkey,
                        #[cfg(test)]
                        query_count,
                    ) || is_exhausted(pkey, cur_seq)
                    {
                        continue;
                    }
                    batch.push(self.make_static_layer_job(scene, pkey, pool::JobPriority::Prefetch(pf_rank), sg, vg));
                    pf_rank += 1;
                    prefetch_slots_claimed = prefetch_slots_claimed.saturating_add(1);
                }
            }
        }

        self.pool.set_active_and_enqueue_batch(active_set, req.gpu_satisfied, batch);
    }

    /// Schedule missing visible per-layer tiles, cold `lod + 2` preview tiles, overview pins, and
    /// pan-ring prefetch while skipping empty layers, hidden layers, and any `(tile, layer)` in
    /// `req.gpu_satisfied` (`TRL-09-A` GPU mip pyramid).
    pub fn schedule_view_layers(&mut self, req: &ScheduleViewRequest<'_>) {
        let Some(scene) = self.scene.as_ref().map(Arc::clone) else {
            return;
        };
        self.active_layer = req.active_layer.min((LAYER_COUNT - 1) as u8);
        let vg = self.view_gen.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        let sg = self.scope_gen.load(Ordering::Acquire);

        if let Ok(rect) = viewport_world_rect(req.view) {
            self.overview_center_world =
                (rect.min_x.saturating_add(rect.max_x.saturating_sub(rect.min_x) / 2), rect.min_y.saturating_add(rect.max_y.saturating_sub(rect.min_y) / 2));
        }
        let overview_spatial = self.compute_overview_tiles(req.view, req.target_lod);
        if self.overview_tiles != overview_spatial {
            self.overview_tiles = overview_spatial;
            self.overview_tiles_gen = self.overview_tiles_gen.saturating_add(1);
        }

        let effective_mask = req.visible_layer_mask & !self.hidden_layers;
        let ordered_layers = self.ordered_populated_layers(&scene, effective_mask);
        let merged_gpu_satisfied;
        let effective_req = if self.gpu_inflight.is_empty() {
            None
        } else {
            let mut merged = req.gpu_satisfied.clone();
            for (&k, &(isg, iseq)) in &self.gpu_inflight {
                if isg == sg && self.is_layer_tile_valid_at(k, iseq) {
                    merged.insert(k);
                }
            }
            merged_gpu_satisfied = merged;
            Some(ScheduleViewRequest {
                view: req.view,
                target_lod: req.target_lod,
                active_layer: req.active_layer,
                visible_layer_mask: req.visible_layer_mask,
                visible_tiles: req.visible_tiles,
                gpu_satisfied: &merged_gpu_satisfied,
                missing_no_fallback: req.missing_no_fallback,
                stale_same_lod: req.stale_same_lod,
                allow_prefetch: req.allow_prefetch,
            })
        };
        let req = effective_req.as_ref().unwrap_or(req);
        let visible_set: BTreeSet<TileKey> = req.visible_tiles.iter().copied().collect();
        let (pan_ring, coarse_prefetch) =
            if self.gpu_brush_active { (Vec::new(), Vec::new()) } else { Self::collect_prefetch_tiles(req, &self.overview_tiles, &visible_set) };
        let prev_lod = self.current_target_lod;
        self.current_target_lod = Some(req.target_lod);
        self.current_visible_tiles = visible_set.clone();
        if req.allow_prefetch {
            self.current_prefetch_tiles = pan_ring.iter().chain(coarse_prefetch.iter()).copied().collect();
        } else if prev_lod != Some(req.target_lod) {
            self.current_prefetch_tiles.clear();
        }

        let mut content_cache: BTreeMap<LayerTileKey, bool> = BTreeMap::new();
        #[cfg(test)]
        let mut query_count = 0usize;
        let cold_coarse = self.collect_cold_coarse_layers(
            &scene,
            req,
            effective_mask,
            &visible_set,
            &mut content_cache,
            #[cfg(test)]
            &mut query_count,
        );
        let overview_layer_keys: BTreeSet<LayerTileKey> = self
            .overview_tiles_for_layers_cached(effective_mask)
            .into_iter()
            .filter(|&okey| !Self::should_defer_overview_for_gpu_mip(&scene, okey, req, &visible_set))
            .collect();
        let plan = ScheduledLayerPlan {
            ordered_layers: &ordered_layers,
            cold_coarse: &cold_coarse,
            overview_layer_keys: &overview_layer_keys,
            coarse_prefetch: &coarse_prefetch,
            pan_ring: &pan_ring,
        };
        let active_set = self.build_schedule_active_set(
            &scene,
            req,
            &plan,
            &mut content_cache,
            #[cfg(test)]
            &mut query_count,
        );

        #[cfg(not(target_arch = "wasm32"))]
        {
            self.enqueue_scheduled_layer_jobs(
                &scene,
                req,
                &plan,
                (sg, vg),
                active_set,
                &mut content_cache,
                #[cfg(test)]
                &mut query_count,
            );
        }

        #[cfg(target_arch = "wasm32")]
        {
            let _ = (vg, cold_coarse, overview_layer_keys, coarse_prefetch, pan_ring, active_set);
            let mut done = 0usize;
            'wasm_vis: for &tile in req.visible_tiles {
                for &layer in &ordered_layers {
                    if done >= 2 {
                        break 'wasm_vis;
                    }
                    let cur_seq = self.layer_edit_seq(layer);
                    let lkey = LayerTileKey::new(tile, layer);
                    if req.gpu_satisfied.contains(&lkey)
                        || self.get_valid_layer_tile(lkey).is_some()
                        || !self.cached_layer_tile_has_content(
                            &scene,
                            &mut content_cache,
                            lkey,
                            #[cfg(test)]
                            &mut query_count,
                        )
                    {
                        continue;
                    }
                    let patch_lookup = |hash: AssetHash, role: PatchAssetRole| {
                        Ok(self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role))
                    };
                    let params = LayerTileComposeParams {
                        index: &scene,
                        key: lkey,
                        scope_gen: sg,
                        validated_seq: cur_seq,
                        elapsed_ms: 0,
                        previews: &[],
                        live_brush: None,
                        live_blend: None,
                        patch_assets: Some(&patch_lookup),
                        allow_parallel_brush: false,
                        cancel: None,
                    };
                    let query = scene.query_tile_layer(lkey.tile, lkey.layer);
                    let is_review = self.is_review_scope();
                    match compose_world_layer_tile_with_checkpoints(
                        &params,
                        &query,
                        Some(LayerTileCheckpointCtx { store: &self.checkpoints, is_review }),
                        &mut |frame| Ok(self.media_wasm.get(&frame.hash)),
                    ) {
                        Ok(composed) => {
                            if let Some(counter) = self.static_baked_by_layer.get(usize::from(layer)) {
                                counter.fetch_add(1, Ordering::Relaxed);
                            }
                            self.insert_layer_tile(
                                lkey,
                                CachedLayerTile {
                                    rgba8: composed.rgba8.map(Arc::new),
                                    validated_seq: cur_seq,
                                    pending_assets: composed.pending_assets.len(),
                                    rendered_objects: composed.rendered_objects,
                                    lru_tick: 0,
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
        #[cfg(test)]
        {
            self.last_schedule_content_queries = query_count;
        }
    }

    /// Mark `(tile, layer)` as currently owned by the L6 GPU static baker (`TRL-09-B`),
    /// preventing CPU workers from duplicate-baking it until completed or cancelled.
    pub fn mark_gpu_tile_inflight(&mut self, key: LayerTileKey, scope_gen: u64, validated_seq: u64) {
        if usize::from(key.layer) >= LAYER_COUNT || scope_gen != self.scope_gen.load(Ordering::Acquire) {
            return;
        }
        self.gpu_inflight.insert(key, (scope_gen, validated_seq));
    }

    /// Release a GPU-in-flight tile mark so CPU workers immediately pick up `key` if needed
    /// (e.g. on per-tile fallback or mid-session `Fault::Lost`).
    pub fn cancel_gpu_tile_inflight(&mut self, key: LayerTileKey) {
        self.gpu_inflight.remove(&key);
    }

    /// Release all GPU-in-flight tile marks (e.g. on `Fault::Lost` -> `CpuTilePresenter` drop).
    pub fn clear_gpu_tiles_inflight(&mut self) {
        self.gpu_inflight.clear();
    }

    /// Return `true` iff `key` is currently marked GPU-in-flight for the active `scope_gen`
    /// and its recorded `validated_seq` is still valid against layer dirty rects.
    pub fn is_gpu_tile_inflight(&self, key: LayerTileKey) -> bool {
        let sg = self.scope_gen.load(Ordering::Acquire);
        self.gpu_inflight.get(&key).is_some_and(|&(isg, iseq)| isg == sg && self.is_layer_tile_valid_at(key, iseq))
    }

    /// Extract a deterministic, purely in-memory GPU static tile bake plan for `key` (`TRL-09-B`,
    /// Contract B), reusing memoized spatial queries, `StrokeDabCache`, and verified `TRL-CHK` /
    /// `REV-01` `Rgba16Unorm` checkpoints.
    ///
    /// Returns [`LayerTileGpuPlan::Empty`] when no visible content touches `key`,
    /// [`LayerTileGpuPlan::Ready`] when all items are eligible for GPU compute rasterization, or
    /// [`LayerTileGpuPlan::FallbackCpu`] when any asset is pending or a precision/budget cap fires.
    pub fn extract_layer_tile_gpu_plan(
        &mut self,
        key: LayerTileKey,
        elapsed_ms: u64,
        is_review: bool,
        max_dabs_per_tile: usize,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<LayerTileGpuPlan> {
        let layer_id = key.layer;
        if usize::from(layer_id) >= LAYER_COUNT {
            return Err(err("LayerTileKey layer index out of bounds"));
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let validated_seq = self.layer_edit_seq(layer_id);

        if !self.memoized_layer_tile_has_content(&scene, key) {
            if is_review {
                self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_review_head(sg, key);
            }
            return Ok(LayerTileGpuPlan::Empty { validated_seq });
        }

        let query = scene.query_tile_layer(key.tile, layer_id);
        let tile_rect = key.tile.physical_rect();
        let compose_params = LayerTileComposeParams {
            index: &scene,
            key,
            scope_gen: sg,
            validated_seq,
            elapsed_ms,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: None,
            allow_parallel_brush: false,
            cancel: None,
        };
        let plan = build_single_layer_plan(&compose_params, &query, tile_rect)?;
        if plan.items.is_empty() {
            if is_review {
                self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_review_head(sg, key);
            }
            return Ok(LayerTileGpuPlan::Empty { validated_seq });
        }

        let target_rev = scene.world().revision;
        let static_len = max_static_checkpointable_len(&scene, &plan.items, None);
        let mut prefix_max_revs = Vec::with_capacity(static_len);
        let mut running_max = 0u64;
        for (ckey, item) in plan.items.iter().take(static_len) {
            running_max = running_max.max(item_max_rev(*ckey, item));
            prefix_max_revs.push(running_max);
        }

        let mut base_checkpoint_rgba16: Option<Arc<Vec<u16>>> = None;
        let mut base_rendered_objects = 0usize;
        let mut start_idx = 0usize;
        let mut matched_checkpoint = false;
        let mut can_store_checkpoints = false;
        let mut scope_active = false;

        {
            let candidate_info =
                self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).candidate_descriptors(sg, key, is_review, target_rev);
            if let Some((can_store, candidates)) = candidate_info {
                scope_active = true;
                can_store_checkpoints = can_store;
                for cand in candidates {
                    let prefix_len = plan.items.partition_point(|(ckey, _)| ckey.created_rev <= cand.cutoff_rev);
                    if prefix_len == 0 || prefix_len != cand.prefix_len || prefix_len > static_len {
                        continue;
                    }
                    if prefix_max_revs.get(prefix_len - 1).is_none_or(|&max_r| max_r > cand.cutoff_rev) {
                        continue;
                    }
                    if prefix_len < plan.items.len() && plan.items.get(prefix_len).is_none_or(|(next_k, _)| cand.cutoff_rev >= next_k.created_rev) {
                        continue;
                    }
                    let Some(prefix_slice) = plan.items.get(..prefix_len) else {
                        continue;
                    };
                    let fp = compute_prefix_fingerprint(&scene, key, prefix_slice, cand.cutoff_rev);
                    if fp != cand.prefix_fingerprint {
                        continue;
                    }
                    let fetched =
                        self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).fetch_verified(sg, key, cand.slot, cand.cutoff_rev, fp);
                    if let Some((rgba16, prefix_rendered)) = fetched {
                        base_checkpoint_rgba16 = Some(rgba16);
                        base_rendered_objects = prefix_rendered;
                        start_idx = prefix_len;
                        matched_checkpoint = true;
                        break;
                    }
                }
                if !matched_checkpoint && (is_review || plan.items.len() >= CHECKPOINT_MIN_ITEMS) {
                    self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record_miss(sg);
                }
            }
        }

        let raw_targets = if scope_active && can_store_checkpoints {
            plan_snapshot_targets(&plan.items, static_len, &prefix_max_revs, start_idx, matched_checkpoint, is_review, target_rev)
        } else {
            Vec::new()
        };

        let world = scene.world();
        let mut gpu_items: Vec<GpuTileItem> = Vec::with_capacity(plan.items.len().saturating_sub(start_idx));
        let mut checkpoint_targets: Vec<GpuCheckpointTarget> = Vec::with_capacity(raw_targets.len());
        let mut total_rendered_objects = base_rendered_objects;
        let mut remaining_dabs = max_dabs_per_tile;
        let mut remaining_rect_bytes = MAX_GPU_RECT_UPLOAD_BYTES;
        let mut next_target_idx = 0usize;

        // If a target sits right at `start_idx` (e.g. ReviewHead promotion of an exact rung hit),
        // promote the already-verified checkpoint directly without emitting an empty GPU readback.
        while let Some(t) = raw_targets.get(next_target_idx)
            && t.prefix_len <= start_idx
        {
            if t.prefix_len == start_idx
                && let Some(ref base_rgba16) = base_checkpoint_rgba16
                && let Some(prefix_slice) = plan.items.get(..start_idx)
            {
                let fp = compute_prefix_fingerprint(&scene, key, prefix_slice, t.cutoff_rev);
                self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert_with_rendered_objects(
                    sg,
                    key,
                    t.slot,
                    BakedLayerCheckpoint { cutoff_rev: t.cutoff_rev, prefix_len: start_idx, prefix_fingerprint: fp, rgba16: Arc::clone(base_rgba16) },
                    base_rendered_objects,
                );
            }
            next_target_idx += 1;
        }

        for (plan_idx, (_, item)) in plan.items.iter().enumerate().skip(start_idx) {
            match item {
                PlanItem::DirectStroke(id) => {
                    let Some(shared) = world.strokes.get(id) else {
                        continue;
                    };
                    let stroke = &shared.stroke;
                    if stroke.brush.is_some() {
                        match pack_world_stroke_for_gpu_tile(stroke, key.tile, remaining_dabs)? {
                            GpuStrokePackOutcome::Empty => {}
                            GpuStrokePackOutcome::FallbackCpu => return Ok(LayerTileGpuPlan::FallbackCpu),
                            GpuStrokePackOutcome::Ready(packed) => {
                                remaining_dabs = remaining_dabs.saturating_sub(packed.dabs.len());
                                gpu_items.push(GpuTileItem::BrushStroke(packed));
                                total_rendered_objects = total_rendered_objects.saturating_add(1);
                            }
                        }
                    } else {
                        match extract_legacy_capsule_gpu_item(stroke, key.tile)? {
                            LegacyCapsuleExtract::Empty => {}
                            LegacyCapsuleExtract::FallbackCpu => return Ok(LayerTileGpuPlan::FallbackCpu),
                            LegacyCapsuleExtract::Ready(cap_item) => {
                                gpu_items.push(cap_item);
                                total_rendered_objects = total_rendered_objects.saturating_add(1);
                            }
                        }
                    }
                }
                PlanItem::DirectPatch(id) => {
                    let Some(shared) = world.patches.get(id) else {
                        continue;
                    };
                    let patch = &shared.patch;
                    let Some(GpuPatchBounds { start_x, start_y, size_x, size_y, bounds }) = patch_tile_bounds_gpu(patch, key.tile)? else {
                        continue;
                    };
                    match &patch.kind {
                        PatchKind::Fill { color, mask_asset, .. } => {
                            let mask = match self.lookup_decoded_patch_asset(*mask_asset, PatchAssetRole::Gray8) {
                                Some(DecodedPatchAsset::Gray(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => f,
                                _ => return Ok(LayerTileGpuPlan::FallbackCpu),
                            };
                            if mask.gray.len() > remaining_rect_bytes {
                                return Ok(LayerTileGpuPlan::FallbackCpu);
                            }
                            remaining_rect_bytes = remaining_rect_bytes.saturating_sub(mask.gray.len());
                            gpu_items.push(GpuTileItem::RectPatchFill {
                                start_x: start_x as f32,
                                start_y: start_y as f32,
                                size_x: size_x as f32,
                                size_y: size_y as f32,
                                bounds,
                                color: color.rgba,
                                preserve_alpha: patch.preserve_alpha,
                                mask,
                            });
                            total_rendered_objects = total_rendered_objects.saturating_add(1);
                        }
                        PatchKind::Blend { asset, mask_asset, .. } => {
                            let rgba = match self.lookup_decoded_patch_asset(*asset, PatchAssetRole::Rgba8) {
                                Some(DecodedPatchAsset::Rgba(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => f,
                                _ => return Ok(LayerTileGpuPlan::FallbackCpu),
                            };
                            let mask = match self.lookup_decoded_patch_asset(*mask_asset, PatchAssetRole::Gray8) {
                                Some(DecodedPatchAsset::Gray(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => f,
                                _ => return Ok(LayerTileGpuPlan::FallbackCpu),
                            };
                            let need = rgba.rgba.len().saturating_add(mask.gray.len());
                            if need > remaining_rect_bytes {
                                return Ok(LayerTileGpuPlan::FallbackCpu);
                            }
                            remaining_rect_bytes = remaining_rect_bytes.saturating_sub(need);
                            gpu_items.push(GpuTileItem::RectPatchBlend {
                                start_x: start_x as f32,
                                start_y: start_y as f32,
                                size_x: size_x as f32,
                                size_y: size_y as f32,
                                bounds,
                                preserve_alpha: patch.preserve_alpha,
                                rgba,
                                mask,
                            });
                            total_rendered_objects = total_rendered_objects.saturating_add(1);
                        }
                    }
                }
                PlanItem::DirectMedia(id) => {
                    let Some(shared) = world.media.get(id) else {
                        continue;
                    };
                    let media = &shared.media;
                    let (_, descriptor) = media.frame_at(elapsed_ms).map_err(|e| err(e.to_string()))?;
                    let (ox, oy, pt) = tile_physical_origin_ticks(key.tile);
                    let pt_d = Double::integer(pt);
                    let p0 = coordinates::point(&media.anchor, media.offset).map_err(|e| err(e.to_string()))?;
                    let p1 =
                        coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(|e| err(e.to_string()))?;
                    let start_x = Double::integer(p0.x.0 - ox).div(pt_d).value();
                    let start_y = Double::integer(p0.y.0 - oy).div(pt_d).value();
                    let end_x = Double::integer(p1.x.0 - ox).div(pt_d).value();
                    let end_y = Double::integer(p1.y.0 - oy).div(pt_d).value();
                    let size_x = end_x - start_x;
                    let size_y = end_y - start_y;
                    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
                        continue;
                    }
                    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as u32;
                    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as u32;
                    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as u32;
                    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as u32;
                    if x0 >= x1 || y0 >= y1 {
                        continue;
                    }
                    let frame_opt = match resolve_media(descriptor)? {
                        Some(f) => Some(f),
                        None => self.lookup_decoded_media_frame(&descriptor.hash),
                    };
                    let Some(frame) = frame_opt else {
                        return Ok(LayerTileGpuPlan::FallbackCpu);
                    };
                    if frame.width == 0 || frame.height == 0 {
                        continue;
                    }
                    if frame.rgba.len() > remaining_rect_bytes {
                        return Ok(LayerTileGpuPlan::FallbackCpu);
                    }
                    remaining_rect_bytes = remaining_rect_bytes.saturating_sub(frame.rgba.len());
                    gpu_items.push(GpuTileItem::RectRgbaOver {
                        start_x: start_x as f32,
                        start_y: start_y as f32,
                        size_x: size_x as f32,
                        size_y: size_y as f32,
                        bounds: [x0, y0, x1, y1],
                        preserve_alpha: media.preserve_alpha,
                        premul: false,
                        nearest: true,
                        rgba: frame,
                    });
                    total_rendered_objects = total_rendered_objects.saturating_add(1);
                }
                PlanItem::Summary(skey, epoch) => {
                    if let Some((bounds, frame)) = rasterize_summary_to_gpu_rect(*skey, epoch, key.tile) {
                        if frame.rgba.len() > remaining_rect_bytes {
                            return Ok(LayerTileGpuPlan::FallbackCpu);
                        }
                        remaining_rect_bytes = remaining_rect_bytes.saturating_sub(frame.rgba.len());
                        gpu_items.push(GpuTileItem::RectRgbaOver {
                            start_x: bounds[0] as f32,
                            start_y: bounds[1] as f32,
                            size_x: bounds[2].saturating_sub(bounds[0]) as f32,
                            size_y: bounds[3].saturating_sub(bounds[1]) as f32,
                            bounds,
                            preserve_alpha: false,
                            premul: true,
                            nearest: true,
                            rgba: frame,
                        });
                    }
                    total_rendered_objects = total_rendered_objects.saturating_add(1);
                }
                PlanItem::PreviewStroke(_) => {
                    return Ok(LayerTileGpuPlan::FallbackCpu);
                }
            }

            let prefix_len_now = plan_idx + 1;
            let mut cached_fp: Option<(u64, [u8; 32])> = None;
            while let Some(target) = raw_targets.get(next_target_idx)
                && target.prefix_len == prefix_len_now
            {
                if let Some(after_item_idx) = gpu_items.len().checked_sub(1)
                    && let Some(prefix_slice) = plan.items.get(..prefix_len_now)
                {
                    let fp = match cached_fp {
                        Some((rev, fp)) if rev == target.cutoff_rev => fp,
                        _ => {
                            let computed = compute_prefix_fingerprint(&scene, key, prefix_slice, target.cutoff_rev);
                            cached_fp = Some((target.cutoff_rev, computed));
                            computed
                        }
                    };
                    checkpoint_targets.push(GpuCheckpointTarget {
                        after_item_idx,
                        cutoff_rev: target.cutoff_rev,
                        prefix_len: prefix_len_now,
                        prefix_fingerprint: fp,
                        rendered_objects: total_rendered_objects,
                        slot_kind: target.slot,
                    });
                }
                next_target_idx += 1;
            }
        }

        if gpu_items.is_empty() && base_checkpoint_rgba16.is_none() {
            return Ok(LayerTileGpuPlan::Empty { validated_seq });
        }

        if scope_active {
            let tail_replayed = plan.items.len().saturating_sub(start_idx);
            self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record_tail_replayed(sg, tail_replayed);
        }

        let aliased = layer_tile_is_all_aliased(&scene, &query, &[], layer_id, false);
        Ok(LayerTileGpuPlan::Ready(GpuTileBakeJob {
            key,
            scope_gen: sg,
            validated_seq,
            is_review,
            aliased,
            base_checkpoint_rgba16,
            base_rendered_objects,
            items: gpu_items,
            checkpoint_targets,
            total_rendered_objects,
        }))
    }

    /// Inform the tile manager whether L6 GPU static brush baking (`TRL-09-B`) is active.
    /// While active, off-screen CPU `pan_ring` and `coarse_prefetch` worker jobs are suppressed
    /// so `50x–120x` zoom-ins do not spin CPU workers baking neighbor multi-bristle tiles.
    pub fn set_gpu_brush_active(&mut self, active: bool) {
        self.gpu_brush_active = active;
    }

    pub fn is_gpu_brush_active(&self) -> bool {
        self.gpu_brush_active
    }

    /// Ingest a GPU-baked static per-layer tile from the non-blocking async readback ring
    /// (`TRL-09-B`), fenced strictly by `(scope_gen, validated_seq)` (`HIC-07`).
    ///
    /// Updates `cpu_cache` and triggers `.ktile` disk persistence while strictly honoring
    /// `REV-01` Review disk-write suppression. Returns `true` iff the tile passed all fences.
    pub fn ingest_gpu_baked_tile(&mut self, key: LayerTileKey, scope_gen: u64, validated_seq: u64, rgba8: Option<Vec<u8>>, rendered_objects: usize) -> bool {
        let l = usize::from(key.layer);
        if l >= LAYER_COUNT || scope_gen != self.scope_gen.load(Ordering::Acquire) {
            return false;
        }
        if rgba8.as_ref().is_some_and(|b| b.len() != TILE_RGBA_BYTES) {
            return false;
        }
        if self.gpu_inflight.get(&key).is_some_and(|&(isg, iseq)| isg == scope_gen && iseq <= validated_seq) {
            self.gpu_inflight.remove(&key);
        }
        let Some(dl) = self.layer_dirty_logs.get(l) else {
            return false;
        };
        if !dl.is_tile_valid(key.tile, validated_seq) {
            return false;
        }
        if let Some(counter) = self.static_baked_by_layer.get(l) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(bytes) = rgba8.as_deref() {
            if self.is_review_scope() {
                self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record_review_disk_write_skipped(scope_gen);
            } else if let (Some(scene), Some(dir)) = (self.scene.as_ref(), self.pool.disk_dir()) {
                let query = scene.query_tile_layer(key.tile, key.layer);
                let hash = scene.layer_tile_content_hash(key, &query);
                pool::write_disk_tile(dir, &hash, bytes, self.pool.disk_max_bytes(), Some(self.pool.prune_state()));
                self.stats.disk_writes = self.stats.disk_writes.saturating_add(1);
            }
        }
        self.insert_layer_tile(key, CachedLayerTile { rgba8: rgba8.map(Arc::new), validated_seq, pending_assets: 0, rendered_objects, lru_tick: 0 });
        true
    }

    /// Ingest a GPU-baked `Rgba16Unorm` `TRL-CHK` / `REV-01` checkpoint into `BakedCheckpointStore`,
    /// strictly fenced by `scope_gen` (`HIC-07`). Returns `true` iff stored.
    pub fn ingest_gpu_checkpoint(&mut self, scope_gen: u64, key: LayerTileKey, target: &GpuCheckpointTarget, rgba16: Vec<u16>) -> bool {
        if usize::from(key.layer) >= LAYER_COUNT || scope_gen != self.scope_gen.load(Ordering::Acquire) || rgba16.len() != CHECKPOINT_RGBA16_LEN {
            return false;
        }
        let ckpt = BakedLayerCheckpoint {
            cutoff_rev: target.cutoff_rev,
            prefix_len: target.prefix_len,
            prefix_fingerprint: target.prefix_fingerprint,
            rgba16: Arc::new(rgba16),
        };
        self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert_with_rendered_objects(
            scope_gen,
            key,
            target.slot_kind,
            ckpt,
            target.rendered_objects,
        )
    }

    fn lookup_decoded_patch_asset(&self, hash: AssetHash, role: PatchAssetRole) -> Option<DecodedPatchAsset> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.patch_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.patches_wasm.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&hash, role)
        }
    }

    fn lookup_decoded_media_frame(&self, hash: &AssetHash) -> Option<Arc<RgbaFrame>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pool.media_store().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(hash)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.media_wasm.get(hash)
        }
    }

    /// Synchronously compose one isolated static per-layer tile (used by deterministic tests and
    /// blocking warm-ups), populating the CPU (and optional `KLTIL01\0` disk) cache.
    pub fn render_static_layer_tile_blocking(
        &mut self,
        key: LayerTileKey,
        elapsed_ms: u64,
        resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<CachedLayerTile> {
        let l = usize::from(key.layer);
        if l >= LAYER_COUNT {
            return Err(err("LayerTileKey layer index out of bounds"));
        }
        if elapsed_ms == 0
            && let Some(hit) = self.get_valid_layer_tile(key)
            && hit.pending_assets == 0
        {
            return Ok(hit);
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let sg = self.scope_gen.load(Ordering::Acquire);
        let cur_seq = self.layer_edit_seq(key.layer);

        if elapsed_ms == 0 && !scene.layer_tile_has_content(key) {
            let empty = CachedLayerTile { rgba8: None, validated_seq: cur_seq, pending_assets: 0, rendered_objects: 0, lru_tick: 0 };
            self.insert_layer_tile(key, empty.clone());
            return Ok(empty);
        }

        let is_review = self.is_review_scope();
        let query = scene.query_tile_layer(key.tile, key.layer);
        #[cfg(not(target_arch = "wasm32"))]
        let disk_content_hash = if elapsed_ms == 0 && self.pool.disk_dir().is_some() {
            let h = scene.layer_tile_content_hash(key, &query);
            if let Some(dir) = self.pool.disk_dir()
                && let Some(rgba8) = pool::read_disk_tile(dir, &h)
            {
                self.stats.disk_hits = self.stats.disk_hits.saturating_add(1);
                let cached = CachedLayerTile { rgba8: Some(Arc::new(rgba8)), validated_seq: cur_seq, pending_assets: 0, rendered_objects: 0, lru_tick: 0 };
                self.insert_layer_tile(key, cached.clone());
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

        let params = LayerTileComposeParams {
            index: &scene,
            key,
            scope_gen: sg,
            validated_seq: cur_seq,
            elapsed_ms,
            previews: &[],
            live_brush: None,
            live_blend: None,
            patch_assets: Some(&patch_lookup),
            allow_parallel_brush: true,
            cancel: None,
        };
        let composed =
            compose_world_layer_tile_with_checkpoints(&params, &query, Some(LayerTileCheckpointCtx { store: &self.checkpoints, is_review }), resolve_media)?;
        if let Some(counter) = self.static_baked_by_layer.get(l) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if composed.pending_assets.is_empty()
            && let Some(bytes) = composed.rgba8.as_deref()
        {
            if is_review {
                self.checkpoints.lock().unwrap_or_else(std::sync::PoisonError::into_inner).record_review_disk_write_skipped(sg);
            } else if let (Some(h), Some(dir)) = (disk_content_hash.as_ref(), self.pool.disk_dir()) {
                pool::write_disk_tile(dir, h, bytes, self.pool.disk_max_bytes(), Some(self.pool.prune_state()));
                self.stats.disk_writes = self.stats.disk_writes.saturating_add(1);
            }
        }
        let cached = CachedLayerTile {
            rgba8: composed.rgba8.map(Arc::new),
            validated_seq: cur_seq,
            pending_assets: composed.pending_assets.len(),
            rendered_objects: composed.rendered_objects,
            lru_tick: 0,
        };
        if composed.pending_assets.is_empty() {
            self.insert_layer_tile(key, cached.clone());
        }
        Ok(cached)
    }

    /// Non-blocking UI-thread composition for active local live-brush tiles on isolated `layer`.
    /// Never rasterizes committed strokes on the UI thread: composites directly onto Layer `layer`'s
    /// isolated transparent RGBA8 base in ~0.1 ms on Frame 0 for ALL 16 layer blend modes, Alpha
    /// Lock, Erase, Behind, and layers underneath other layers!
    #[allow(clippy::type_complexity)]
    pub fn render_live_layer_tiles_nonblocking<'a>(
        &mut self,
        layer: u8,
        items: &[(TileKey, u64, bool, Option<(StrokeId, &'a RasterizedBrushStroke)>)],
        local_stroke_id: StrokeId,
        _elapsed_ms: u64,
        previews: &[SharedStroke],
        _resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<Vec<(TileKey, LayerTileComposeResult)>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if usize::from(layer) >= LAYER_COUNT {
            return Err(err("Live layer index out of bounds"));
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let cur_seq = self.layer_edit_seq(layer);

        if self.active_local_stroke != Some((layer, local_stroke_id)) {
            self.active_local_stroke = Some((layer, local_stroke_id));
            self.active_local_tiles.clear();
            self.live_fallback_base_cache.clear();
        }
        for &(tile, ..) in items {
            self.active_local_tiles.insert(LayerTileKey::new(tile, layer));
        }

        let world = scene.world();
        let active_previews: Vec<SharedStroke> =
            previews.iter().filter(|p| p.visible && p.stroke.layer == layer && !world.strokes.contains_key(&p.stroke.id)).cloned().collect();
        let all_aliased = Self::are_live_previews_aliased(&active_previews);

        let prepared: Vec<PreparedLiveLayerItem<'a>> = items
            .iter()
            .map(|&(tile, bg_sig, has_anim, live_brush)| {
                self.prepare_live_layer_base(&scene, cur_seq, LayerTileKey::new(tile, layer), bg_sig, has_anim, Some(local_stroke_id), live_brush)
            })
            .collect();

        #[cfg(not(target_arch = "wasm32"))]
        if prepared.len() >= 2 {
            use rayon::prelude::*;
            let results: Vec<Result<(TileKey, bool, LayerTileComposeResult)>> = prepared
                .par_iter()
                .map(|item| {
                    let key = LayerTileKey::new(item.tile, layer);
                    let (rgba8, rendered_objects) =
                        composite_previews_onto_layer_rgba8(key, &active_previews, item.live_brush, item.base_rgba.as_deref().map(Vec::as_slice), all_aliased)?;
                    let res = LayerTileComposeResult {
                        rgba8,
                        pending_assets: BTreeSet::new(),
                        rendered_objects,
                        cancelled: false,
                        used_stale_base: !item.exact_static,
                    };
                    Ok((item.tile, item.base_rgba.is_none() || item.coarse_fallback, res))
                })
                .collect();
            let mut out = Vec::with_capacity(results.len());
            for r in results {
                let (tile, missing_or_coarse_base, res) = r?;
                self.record_live_provisional_state(LayerTileKey::new(tile, layer), local_stroke_id, cur_seq, missing_or_coarse_base, &res);
                out.push((tile, res));
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(prepared.len());
        for item in prepared {
            let key = LayerTileKey::new(item.tile, layer);
            let missing_or_coarse_base = item.base_rgba.is_none() || item.coarse_fallback;
            let (rgba8, rendered_objects) =
                composite_previews_onto_layer_rgba8(key, &active_previews, item.live_brush, item.base_rgba.as_deref().map(Vec::as_slice), all_aliased)?;
            let res =
                LayerTileComposeResult { rgba8, pending_assets: BTreeSet::new(), rendered_objects, cancelled: false, used_stale_base: !item.exact_static };
            self.record_live_provisional_state(key, local_stroke_id, cur_seq, missing_or_coarse_base, &res);
            out.push((item.tile, res));
        }
        Ok(out)
    }

    /// Non-blocking isolated Layer-`live_blend.layer` live color-smudge / blender preview compositing
    /// directly onto Layer L's transparent RGBA8 base (Frame-0 exact for all 16 blend modes + Alpha Lock!).
    pub fn render_live_blend_layer_tiles(
        &mut self,
        tiles: &[TileKey],
        _elapsed_ms: u64,
        previews: &[SharedStroke],
        live_blend: LiveBlendPreview<'_>,
        _resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    ) -> Result<Vec<(TileKey, LayerTileComposeResult)>> {
        if tiles.is_empty() {
            return Ok(Vec::new());
        }
        let layer = live_blend.layer;
        if usize::from(layer) >= LAYER_COUNT {
            return Err(err("Live blend layer index out of bounds"));
        }
        let scene = self.scene.as_ref().map(Arc::clone).ok_or_else(|| err("No active world scene in tile manager"))?;
        let cur_seq = self.layer_edit_seq(layer);
        let world = scene.world();
        let preserve_alpha = world.layers.get(usize::from(layer)).is_some_and(|l| l.lock_alpha);
        let active_previews: Vec<SharedStroke> =
            previews.iter().filter(|p| p.visible && p.stroke.layer == layer && !world.strokes.contains_key(&p.stroke.id)).cloned().collect();

        let prepared: Vec<PreparedLiveLayerItem<'_>> =
            tiles.iter().map(|&tile| self.prepare_live_layer_base(&scene, cur_seq, LayerTileKey::new(tile, layer), 0, false, None, None)).collect();

        let compose_one = |tile: TileKey, base_arc: Option<&Arc<Vec<u8>>>, exact_static: bool| -> Result<(TileKey, LayerTileComposeResult)> {
            let key = LayerTileKey::new(tile, layer);
            let (after_previews, prev_count) = if active_previews.is_empty() {
                (None, 0)
            } else {
                composite_previews_onto_layer_rgba8(key, &active_previews, None, base_arc.map(|v| v.as_slice()), false)?
            };
            let blend_base = if active_previews.is_empty() { base_arc.map(|v| v.as_slice()) } else { after_previews.as_deref() };
            let rgba8 = composite_live_blend_onto_layer_rgba8(key, &live_blend, blend_base, preserve_alpha);
            Ok((
                tile,
                LayerTileComposeResult {
                    rgba8,
                    pending_assets: BTreeSet::new(),
                    rendered_objects: prev_count.saturating_add(1),
                    cancelled: false,
                    used_stale_base: !exact_static,
                },
            ))
        };

        #[cfg(not(target_arch = "wasm32"))]
        if prepared.len() >= 2 {
            use rayon::prelude::*;
            let results: Vec<Result<(TileKey, LayerTileComposeResult)>> =
                prepared.par_iter().map(|item| compose_one(item.tile, item.base_rgba.as_ref(), item.exact_static)).collect();
            let mut out = Vec::with_capacity(results.len());
            for r in results {
                out.push(r?);
            }
            return Ok(out);
        }

        let mut out = Vec::with_capacity(prepared.len());
        for item in prepared {
            out.push(compose_one(item.tile, item.base_rgba.as_ref(), item.exact_static)?);
        }
        Ok(out)
    }

    fn are_live_previews_aliased(previews: &[SharedStroke]) -> bool {
        let mut any = false;
        for p in previews {
            if let Some(b) = p.stroke.brush.as_deref() {
                any = true;
                if !b.aliased {
                    return false;
                }
            }
        }
        any
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_live_layer_base<'a>(
        &mut self,
        scene: &WorldSceneIndex,
        cur_seq: u64,
        key: LayerTileKey,
        bg_sig: u64,
        has_anim: bool,
        local_stroke_id: Option<StrokeId>,
        live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    ) -> PreparedLiveLayerItem<'a> {
        let tile = key.tile;
        if has_anim {
            if bg_sig != 0
                && let Some(hit) = self.get_valid_dynamic_layer_tile(key, bg_sig)
            {
                return PreparedLiveLayerItem { tile, base_rgba: hit.rgba8, exact_static: true, coarse_fallback: false, live_brush };
            }
            if let Some(prev) = self.get_any_valid_dynamic_layer_tile(key) {
                return PreparedLiveLayerItem { tile, base_rgba: prev.rgba8, exact_static: true, coarse_fallback: false, live_brush };
            }
            if let Some(cpu) = self.get_valid_layer_tile(key) {
                return PreparedLiveLayerItem { tile, base_rgba: cpu.rgba8, exact_static: true, coarse_fallback: false, live_brush };
            }
            if let Some((_, handoff_rgba8, exact)) = self.get_live_handoff_for_stroke(key, local_stroke_id, scene) {
                return PreparedLiveLayerItem { tile, base_rgba: Some(handoff_rgba8), exact_static: exact, coarse_fallback: false, live_brush };
            }
            if !scene.layer_tile_has_content(key) {
                return PreparedLiveLayerItem { tile, base_rgba: None, exact_static: true, coarse_fallback: false, live_brush };
            }
            let (base_rgba, coarse_fallback) = match self.get_any_layer_tile(key).and_then(|c| c.rgba8) {
                Some(rgba) => (Some(rgba), false),
                None => self.cached_or_synthesize_live_fallback(key, cur_seq),
            };
            return PreparedLiveLayerItem { tile, base_rgba, exact_static: false, coarse_fallback, live_brush };
        }

        if let Some(cpu) = self.get_valid_layer_tile(key) {
            return PreparedLiveLayerItem { tile, base_rgba: cpu.rgba8, exact_static: true, coarse_fallback: false, live_brush };
        }
        let stale_cpu = self.get_any_layer_tile(key);
        let cpu_seq = stale_cpu.as_ref().map_or(0, |c| c.validated_seq);
        if let Some((_, handoff_rgba8, exact)) = self.get_live_handoff_for_stroke(key, local_stroke_id, scene).filter(|(h_seq, _, _)| *h_seq >= cpu_seq) {
            return PreparedLiveLayerItem { tile, base_rgba: Some(handoff_rgba8), exact_static: exact, coarse_fallback: false, live_brush };
        }
        if let Some(blend) = self.live_blend_handoff.get(&key)
            && blend.min_static_seq >= cpu_seq
        {
            return PreparedLiveLayerItem {
                tile,
                base_rgba: Some(Arc::clone(&blend.rgba8)),
                exact_static: blend.patch_id.is_some(),
                coarse_fallback: false,
                live_brush,
            };
        }
        if !scene.layer_tile_has_content(key) {
            return PreparedLiveLayerItem { tile, base_rgba: None, exact_static: true, coarse_fallback: false, live_brush };
        }
        let (base_rgba, coarse_fallback) = match stale_cpu.and_then(|c| c.rgba8) {
            Some(rgba) => (Some(rgba), false),
            None => self.cached_or_synthesize_live_fallback(key, cur_seq),
        };
        PreparedLiveLayerItem { tile, base_rgba, exact_static: false, coarse_fallback, live_brush }
    }

    fn cached_or_synthesize_live_fallback(&mut self, key: LayerTileKey, cur_seq: u64) -> (Option<Arc<Vec<u8>>>, bool) {
        if let Some(entry) = self.live_fallback_base_cache.get(&key)
            && entry.seq == cur_seq
        {
            return (entry.rgba.clone(), entry.coarse_fallback);
        }
        #[cfg(test)]
        {
            self.live_fallback_synth_calls = self.live_fallback_synth_calls.saturating_add(1);
        }
        let (synthesized, coarse_fallback) = match self.synthesize_layer_fallback_rgba8_with_lod(key) {
            Some((src_lod, rgba)) => (Some(rgba), src_lod > key.tile.lod),
            None => (None, false),
        };
        if !self.live_fallback_base_cache.contains_key(&key)
            && self.live_fallback_base_cache.len() >= MAX_LIVE_FALLBACK_BASE_CACHE
            && let Some(evict) = self.live_fallback_base_cache.keys().next().copied()
        {
            self.live_fallback_base_cache.remove(&evict);
        }
        self.live_fallback_base_cache.insert(key, CachedLiveFallbackBase { seq: cur_seq, rgba: synthesized.clone(), coarse_fallback });
        (synthesized, coarse_fallback)
    }

    fn record_live_provisional_state(
        &mut self,
        key: LayerTileKey,
        local_stroke_id: StrokeId,
        cur_seq: u64,
        missing_or_coarse_base: bool,
        res: &LayerTileComposeResult,
    ) {
        if missing_or_coarse_base && res.used_stale_base {
            self.provisional_live_tiles.insert(key, (local_stroke_id, cur_seq));
        } else {
            self.provisional_live_tiles.remove(&key);
        }
    }
}

enum LegacyCapsuleExtract {
    Empty,
    Ready(GpuTileItem),
    FallbackCpu,
}

fn extract_legacy_capsule_gpu_item(stroke: &photocraft_scene::Stroke, tile: TileKey) -> Result<LegacyCapsuleExtract> {
    if stroke.points.is_empty() {
        return Ok(LegacyCapsuleExtract::Empty);
    }
    if stroke.points.len() > 16_384 {
        return Ok(LegacyCapsuleExtract::FallbackCpu);
    }
    let (ox, oy, pt) = tile_physical_origin_ticks(tile);
    let anchor_unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
    let pt_d = Double::integer(pt);
    let scale = Double::integer(anchor_unit).div(pt_d).value();
    if !scale.is_finite() || scale <= 0.0 {
        return Ok(LegacyCapsuleExtract::Empty);
    }
    let width = stroke.width * scale;
    if !width.is_finite() || width <= 0.0 {
        return Ok(LegacyCapsuleExtract::Empty);
    }
    if width > MAX_GPU_LEGACY_CAPSULE_WIDTH {
        return Ok(LegacyCapsuleExtract::FallbackCpu);
    }
    let outer = if width < 1.0 { 1.0 } else { width * 0.5 + 0.5 };
    let sub_scale = if width < 1.0 { width } else { 1.0 };
    let side_f = f64::from(TILE_PHYSICAL);
    let mut pts = Vec::with_capacity(stroke.points.len());
    let mut any_intersects = false;
    for p in &stroke.points {
        let w = coordinates::point(&stroke.anchor, *p).map_err(|e| err(e.to_string()))?;
        let tx = Double::integer(w.x.0 - ox).div(pt_d).value();
        let ty = Double::integer(w.y.0 - oy).div(pt_d).value();
        if !tx.is_finite() || !ty.is_finite() {
            return Ok(LegacyCapsuleExtract::FallbackCpu);
        }
        pts.push([tx as f32, ty as f32]);
    }
    if pts.len() == 1 {
        if let Some(&p0) = pts.first() {
            let x = f64::from(p0[0]);
            let y = f64::from(p0[1]);
            any_intersects = x + outer > 0.0 && x - outer < side_f && y + outer > 0.0 && y - outer < side_f;
        }
    } else {
        for pair in pts.windows(2) {
            if let [a, b] = pair {
                let min_x = f64::from(a[0].min(b[0])) - outer;
                let max_x = f64::from(a[0].max(b[0])) + outer;
                let min_y = f64::from(a[1].min(b[1])) - outer;
                let max_y = f64::from(a[1].max(b[1])) + outer;
                if max_x > 0.0 && min_x < side_f && max_y > 0.0 && min_y < side_f {
                    any_intersects = true;
                    break;
                }
            }
        }
    }
    if !any_intersects {
        return Ok(LegacyCapsuleExtract::Empty);
    }
    Ok(LegacyCapsuleExtract::Ready(GpuTileItem::LegacyCapsule {
        pts,
        outer: outer as f32,
        sub_scale: sub_scale as f32,
        color: stroke.color.rgba,
        erase: stroke.erase,
        preserve_alpha: stroke.preserve_alpha,
    }))
}

#[cfg(test)]
mod gpu_plan_tests {
    use super::*;
    use crate::world_brush::{MAX_GPU_DABS_PER_TILE_DESKTOP, to_stroke_brush};
    use crate::world_tiles::compose::CHECKPOINT_STRIDE;
    use photocraft_paint::presets;
    use photocraft_scene::shared::{AcceptedOp, DeviceId, WorldOp};
    use photocraft_scene::spatial::select_target_lod;
    use photocraft_scene::{OwnerId, Srgba, Stroke};

    fn hex_id(n: u128) -> String {
        format!("{n:032x}")
    }

    fn make_world_with_strokes(count: usize, width: f64, with_brush: bool) -> (CanvasId, WorldState) {
        let canvas = CanvasId::new(&hex_id(1)).unwrap();
        let owner = OwnerId::new(&hex_id(2)).unwrap();
        let dev = DeviceId::new(&hex_id(3)).unwrap();
        let mut world = WorldState::new(canvas, owner, "GPU Plan Test".into()).unwrap();
        let all = presets::builtin();
        let rake = all.iter().find(|p| p.name == "Rake").unwrap();
        let brush = to_stroke_brush(&rake.brush, 1.0, false).unwrap();
        for i in 0..count {
            let rev = (i as u64) + 1;
            let stroke = Stroke {
                id: StrokeId::new(&hex_id(100 + i as u128)).unwrap(),
                canvas,
                owner,
                revision: 0,
                anchor: Default::default(),
                points: vec![[0.0, (i % 8) as f64 * 2.0], [32.0, (i % 8) as f64 * 2.0 + 4.0]],
                width,
                color: Srgba { rgba: [0.2, 0.4, 0.9, 1.0] },
                erase: false,
                preserve_alpha: false,
                brush: with_brush.then(|| Box::new(brush.clone())),
                samples: None,
                layer: 0,
            };
            let seq = world.next_sequence(dev).unwrap();
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&hex_id(1000 + i as u128)).unwrap(),
                        canvas,
                        author: owner,
                        device: dev,
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }
        (canvas, world)
    }

    fn tile_at_origin(canvas: CanvasId, zoom: f64) -> TileKey {
        let base = Viewport { camera: coordinates::home(canvas), width: 512, height: 512 };
        let cam = if (zoom - 1.0).abs() <= 1e-9 { base.camera } else { coordinates::zoom_at(&base, [256.0, 256.0], zoom).unwrap() };
        let view = Viewport { camera: cam, width: 512, height: 512 };
        let lod = select_target_lod(&view, 1.0, 64, None).unwrap();
        let center = coordinates::center(&view.camera).unwrap();
        let span = tile_span(lod);
        TileKey { lod, tx: center.x.0.div_euclid(span), ty: center.y.0.div_euclid(span) }
    }

    #[test]
    fn gpu_plan_checkpoint_reuse_ingest_and_scope_fencing() {
        let (canvas, world) = make_world_with_strokes(CHECKPOINT_STRIDE + 5, 32.0, true);
        let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        let scope = ScopeKey::new(1, "https://example.invalid", "owner", "dev", canvas, None);
        mgr.set_scope(scope.clone(), index);

        let tile = tile_at_origin(canvas, 1.0);
        let key = LayerTileKey::new(tile, 0);
        let empty_key = LayerTileKey::new(tile, 1);

        let LayerTileGpuPlan::Empty { .. } = mgr.extract_layer_tile_gpu_plan(empty_key, 0, false, MAX_GPU_DABS_PER_TILE_DESKTOP, &mut |_| Ok(None)).unwrap()
        else {
            panic!("unused layer 1 should plan Empty");
        };

        let LayerTileGpuPlan::Ready(job1) = mgr.extract_layer_tile_gpu_plan(key, 0, false, MAX_GPU_DABS_PER_TILE_DESKTOP, &mut |_| Ok(None)).unwrap() else {
            panic!("layer 0 should plan Ready");
        };
        assert_eq!(job1.items.len(), CHECKPOINT_STRIDE + 5);
        assert!(job1.base_checkpoint_rgba16.is_none());
        assert_eq!(job1.checkpoint_targets.len(), 1);
        let target = job1.checkpoint_targets[0];
        assert_eq!(target.prefix_len, CHECKPOINT_STRIDE);
        assert_eq!(target.after_item_idx, CHECKPOINT_STRIDE - 1);

        // Wrong scope_gen must be rejected by `ingest_gpu_checkpoint` and `ingest_gpu_baked_tile` (HIC-07).
        let stale_sg = job1.scope_gen.saturating_add(99);
        assert!(!mgr.ingest_gpu_checkpoint(stale_sg, key, &target, vec![0u16; CHECKPOINT_RGBA16_LEN]));
        assert!(!mgr.ingest_gpu_baked_tile(key, stale_sg, job1.validated_seq, Some(vec![255u8; TILE_RGBA_BYTES]), job1.total_rendered_objects));
        assert!(mgr.get_valid_layer_tile(key).is_none());

        // Valid scope_gen stores the TRL-CHK milestone rung, and subsequent plan reuses it!
        assert!(mgr.ingest_gpu_checkpoint(job1.scope_gen, key, &target, vec![12345u16; CHECKPOINT_RGBA16_LEN]));
        let LayerTileGpuPlan::Ready(job2) = mgr.extract_layer_tile_gpu_plan(key, 0, false, MAX_GPU_DABS_PER_TILE_DESKTOP, &mut |_| Ok(None)).unwrap() else {
            panic!("second plan with cached rung should be Ready");
        };
        assert!(job2.base_checkpoint_rgba16.is_some());
        assert_eq!(job2.items.len(), 5, "only the 5 items after the 50-item milestone should remain");
        assert_eq!(mgr.checkpoint_stats().milestone_hits, 1);

        // GPU inflight mark tracks current scope/seq and clears on ingest or cancel.
        mgr.mark_gpu_tile_inflight(key, job1.scope_gen, job1.validated_seq);
        assert!(mgr.is_gpu_tile_inflight(key));
        mgr.cancel_gpu_tile_inflight(key);
        assert!(!mgr.is_gpu_tile_inflight(key));

        mgr.mark_gpu_tile_inflight(key, job1.scope_gen, job1.validated_seq);
        assert!(mgr.ingest_gpu_baked_tile(key, job1.scope_gen, job1.validated_seq, Some(vec![200u8; TILE_RGBA_BYTES]), job1.total_rendered_objects));
        assert!(!mgr.is_gpu_tile_inflight(key));
        assert!(mgr.get_valid_layer_tile(key).is_some());

        // Review scope suppresses disk writes on ingest_gpu_baked_tile (`REV-01`).
        let review_scope = ScopeKey::new(1, "https://example.invalid", "owner", "dev", canvas, Some(world.revision));
        let index2 = Arc::new(WorldSceneIndex::new(&world).unwrap());
        mgr.set_scope(review_scope, index2);
        let r_sg = mgr.scope_gen();
        let r_seq = mgr.layer_edit_seq(0);
        assert!(mgr.ingest_gpu_baked_tile(key, r_sg, r_seq, Some(vec![180u8; TILE_RGBA_BYTES]), 1));
        #[cfg(not(target_arch = "wasm32"))]
        assert_eq!(mgr.checkpoint_stats().review_disk_writes_skipped, 1);
    }

    #[test]
    fn gpu_plan_legacy_capsule_and_huge_capsule_fallback() {
        let (canvas, world_ok) = make_world_with_strokes(2, 12.0, false);
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(2, "https://example.invalid", "o", "d", canvas, None), Arc::new(WorldSceneIndex::new(&world_ok).unwrap()));
        let tile = tile_at_origin(canvas, 1.0);
        let LayerTileGpuPlan::Ready(job) =
            mgr.extract_layer_tile_gpu_plan(LayerTileKey::new(tile, 0), 0, false, MAX_GPU_DABS_PER_TILE_DESKTOP, &mut |_| Ok(None)).unwrap()
        else {
            panic!("normal legacy capsule should plan Ready");
        };
        assert_eq!(job.items.len(), 2);
        assert!(matches!(job.items[0], GpuTileItem::LegacyCapsule { .. }));

        // Physical width > 2048 px (64 px stroke viewed at 100x zoom -> 6400 px) must return FallbackCpu (`raster_huge_capsule`).
        let (canvas2, world_huge) = make_world_with_strokes(1, 64.0, false);
        mgr.set_scope(ScopeKey::new(3, "https://example.invalid", "o", "d", canvas2, None), Arc::new(WorldSceneIndex::new(&world_huge).unwrap()));
        let tile2 = tile_at_origin(canvas2, 100.0);
        let plan_huge = mgr.extract_layer_tile_gpu_plan(LayerTileKey::new(tile2, 0), 0, false, MAX_GPU_DABS_PER_TILE_DESKTOP, &mut |_| Ok(None)).unwrap();
        assert!(matches!(plan_huge, LayerTileGpuPlan::FallbackCpu));
    }

    #[test]
    fn gpu_inflight_skips_cpu_worker_duplication_and_recovers_on_cancel_or_dirty() {
        let (canvas, world) = make_world_with_strokes(3, 24.0, true);
        let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(4, "https://example.invalid", "o", "d", canvas, None), Arc::clone(&index));

        let view = Viewport { camera: coordinates::home(canvas), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, mgr.budget().max_visible_tiles, None).unwrap();
        let tiles = photocraft_scene::spatial::visible_tiles(&view, lod, mgr.budget().max_visible_tiles).unwrap();
        let sg = mgr.scope_gen();
        let seq = mgr.layer_edit_seq(0);
        for &t in &tiles {
            mgr.mark_gpu_tile_inflight(LayerTileKey::new(t, 0), sg, seq);
        }
        let empty = BTreeSet::new();
        mgr.schedule_view_layers(&ScheduleViewRequest {
            view: &view,
            target_lod: lod,
            visible_tiles: &tiles,
            visible_layer_mask: 1,
            active_layer: 0,
            missing_no_fallback: &[],
            stale_same_lod: &empty,
            gpu_satisfied: &empty,
            allow_prefetch: false,
        });
        assert_eq!(mgr.stats().pending_jobs, 0, "GPU-inflight tiles must not be enqueued on CPU workers");

        // Stale dirty-rect invalidation drops affected `gpu_inflight` marks and rejects stale ingest.
        let tile0 = tiles[0];
        let key0 = LayerTileKey::new(tile0, 0);
        assert!(mgr.is_gpu_tile_inflight(key0));
        let delta = SceneDirtyDelta::from_rect(0, tile0.physical_rect());
        mgr.update_scene(index, &delta);
        assert!(!mgr.is_gpu_tile_inflight(key0), "dirty rect on layer 0 must clear stale gpu_inflight");
        assert!(
            !mgr.ingest_gpu_baked_tile(key0, sg, seq, Some(vec![128u8; TILE_RGBA_BYTES]), 3),
            "stale validated_seq ingest must be rejected after dirty-rect edit"
        );
    }
}

#[cfg(test)]
mod tests;
