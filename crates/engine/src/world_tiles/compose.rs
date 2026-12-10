//! Direct `260×260` (`TILE_PHYSICAL`) CPU tile compositor with global chronological
//! shared-paper compositing, straddling summary epoch ordering, and bounded multi-band
//! dynamic composition (`DynamicSplitCache`) for overlapping local/peer strokes and
//! multiple animated `SharedMedia` objects.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{DeviceId, MediaId, SharedMedia, SharedStroke};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, WorldRect, pixel_ticks, stroke_world_rect, tile_span};
use photocraft_scene::{Stroke, StrokeId, coordinates};

use super::index::{ChronologicalKey, SceneObject, SummaryEpoch, SummaryKey, TileQuery, WorldSceneIndex};
use crate::world_brush::{
    MAX_BRUSH_WORK_SAMPLES, RasterizedBrushStroke, WORLD_BRUSH_TILE, composite_brush_onto_layer, composite_brush_onto_rgba8_tile, pack_world_tile_rgba8,
    rasterize_world_stroke_in_tile,
};
use crate::{EngineError, Result};

const SIDE: usize = TILE_PHYSICAL as usize;
const TILE_PIXELS: usize = SIDE * SIDE;
const BAND_BYTES: usize = TILE_PIXELS * std::mem::size_of::<[f32; 4]>();
/// Cooperative cancellation check stride for dense direct stroke lists.
const CANCEL_STROKE_STRIDE: usize = 32;

fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

/// Platform-neutral decoded RGBA8 media frame (WASM- and native-compatible).
#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<image::RgbaImage> for RgbaFrame {
    fn from(img: image::RgbaImage) -> Self {
        let (width, height) = img.dimensions();
        Self { width, height, rgba: img.into_raw() }
    }
}

/// Output of composing a single `260×260` world tile.
pub struct TileComposeResult {
    pub rgba8: Vec<u8>,
    pub pending_assets: BTreeSet<AssetHash>,
    pub device_layers: usize,
    pub rendered_objects: usize,
    pub cancelled: bool,
    /// True when a UI-thread live-brush composition reused the last valid cached animation
    /// frame from `DynamicSplitCache` instead of blocking on animated-media recomposition;
    /// the caller should schedule an async dynamic tile job to warm the new animation frame.
    pub used_stale_anim_cache: bool,
    /// True when a UI-thread live-brush composition encountered a cold `DynamicSplitCache`
    /// on a tile requiring W4 split-band isolation (devices ordered after the local author,
    /// peer previews, or Erase/Behind/non-Normal blend modes) and returned a fast non-blocking
    /// preview while `WarmSplitBands` populates the exact `[f32; 4]` bands off-thread.
    pub used_cold_split_fallback: bool,
    /// True when a UI-thread live-brush composition did not yet have an exact valid committed
    /// base tile for the current `edit_seq` and composited onto a non-white provisional fallback
    /// (live handoff, previous cached tile, or resampled ancestor/child) while the static tile
    /// finishes rasterizing off-thread.
    pub used_stale_base: bool,
}

/// Double-double (`106`-bit) helper matching `world_brush.rs` and `photocraft_scene::render`
/// for exact tile-relative coordinates across depths `0..=12`.
#[derive(Clone, Copy)]
struct Double {
    hi: f64,
    lo: f64,
}

impl Double {
    fn scalar(v: f64) -> Self {
        Self { hi: v, lo: 0.0 }
    }

    fn integer(v: i128) -> Self {
        let hi = v as f64;
        let lo = v.saturating_sub(hi as i128) as f64;
        Self::sum(hi, lo)
    }

    fn sum(a: f64, b: f64) -> Self {
        let s = a + b;
        let v = s - a;
        Self { hi: s, lo: (a - (s - v)) + (b - v) }
    }

    fn add(self, o: Self) -> Self {
        let s = Self::sum(self.hi, o.hi);
        Self::sum(s.hi, s.lo + self.lo + o.lo)
    }

    fn sub(self, o: Self) -> Self {
        self.add(Self { hi: -o.hi, lo: -o.lo })
    }

    fn mul(self, o: Self) -> Self {
        let p = self.hi * o.hi;
        let e = self.hi.mul_add(o.hi, -p);
        Self::sum(p, e + self.hi * o.lo + self.lo * o.hi)
    }

    fn div(self, o: Self) -> Self {
        let q1 = self.hi / o.hi;
        let r = self.sub(o.mul(Self::scalar(q1)));
        let q2 = (r.hi + r.lo) / o.hi;
        Self::sum(q1, q2)
    }

    fn value(self) -> f64 {
        self.hi + self.lo
    }
}

#[inline]
fn tile_origin_ticks(tile: TileKey) -> (i128, i128, i128) {
    let pt = pixel_ticks(tile.lod);
    let span = tile_span(tile.lod);
    let apron = pt.saturating_mul(i128::from(TILE_APRON));
    let ox = tile.tx.saturating_mul(span).saturating_sub(apron);
    let oy = tile.ty.saturating_mul(span).saturating_sub(apron);
    (ox, oy, pt)
}

#[derive(Clone)]
enum PlanItem {
    DirectStroke(StrokeId),
    DirectMedia(MediaId),
    Summary(SummaryKey, SummaryEpoch),
    PreviewStroke(usize),
}

struct TilePlan {
    items: Vec<(ChronologicalKey, PlanItem)>,
    has_preview: bool,
    earliest_anim_rev: Option<u64>,
}

/// Bounded LRU cache of pre-composited premultiplied `[f32; 4]` transparent ink-layer
/// static bands and animated-media accepted prefixes (`<= 80 MiB` desktop = 77 bands /
/// `<= 48 MiB` conservative = 46 bands), keyed by content/revision `band_hash` without
/// global `validated_seq` or `DeviceId` so unrelated tile edits stay warm.
pub struct DynamicSplitCache {
    max_bytes: usize,
    used_bytes: usize,
    entries: BTreeMap<SplitBandKey, Arc<Vec<[f32; 4]>>>,
    latest_anim: BTreeMap<(u64, TileKey), ([u8; 32], SplitBandKey)>,
    order: VecDeque<SplitBandKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SplitBandKey {
    scope_gen: u64,
    tile: TileKey,
    band_hash: [u8; 32],
}

impl DynamicSplitCache {
    pub fn new(max_bytes: usize) -> Self {
        Self { max_bytes, used_bytes: 0, entries: BTreeMap::new(), latest_anim: BTreeMap::new(), order: VecDeque::new() }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.latest_anim.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn contains_key(&self, key: &SplitBandKey) -> bool {
        self.entries.contains_key(key)
    }

    fn has_latest_anim(&self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> bool {
        self.latest_anim.get(&(scope_gen, tile)).is_some_and(|(sig, k)| *sig == static_sig && self.entries.contains_key(k))
    }

    fn get(&mut self, key: &SplitBandKey) -> Option<Arc<Vec<[f32; 4]>>> {
        let hit = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        Some(hit)
    }

    fn get_latest_anim(&mut self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> Option<Arc<Vec<[f32; 4]>>> {
        let key = self.latest_anim.get(&(scope_gen, tile)).filter(|(sig, _)| *sig == static_sig).map(|(_, k)| k.clone())?;
        self.get(&key)
    }

    fn insert(&mut self, key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        if BAND_BYTES > self.max_bytes {
            return;
        }
        if self.entries.contains_key(&key) {
            if let Some(pos) = self.order.iter().position(|k| *k == key) {
                self.order.remove(pos);
                self.order.push_back(key);
            }
            return;
        }
        while self.used_bytes.saturating_add(BAND_BYTES) > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                self.used_bytes = self.used_bytes.saturating_sub(BAND_BYTES);
                self.latest_anim.retain(|_, (_, k)| *k != oldest);
            }
        }
        if self.used_bytes.saturating_add(BAND_BYTES) <= self.max_bytes {
            self.entries.insert(key.clone(), buf);
            self.order.push_back(key);
            self.used_bytes = self.used_bytes.saturating_add(BAND_BYTES);
        }
    }

    fn insert_anim_accepted(&mut self, static_sig: [u8; 32], key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        let lookup = (key.scope_gen, key.tile);
        self.insert(key.clone(), buf);
        if self.entries.contains_key(&key) {
            self.latest_anim.insert(lookup, (static_sig, key));
        }
    }
}

enum SplitCacheRef<'a> {
    Direct(&'a mut DynamicSplitCache),
    Shared(&'a std::sync::Mutex<DynamicSplitCache>),
}

impl SplitCacheRef<'_> {
    fn get(&mut self, key: &SplitBandKey) -> Option<Arc<Vec<[f32; 4]>>> {
        match self {
            SplitCacheRef::Direct(c) => c.get(key),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key),
        }
    }

    fn get_latest_anim(&mut self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> Option<Arc<Vec<[f32; 4]>>> {
        match self {
            SplitCacheRef::Direct(c) => c.get_latest_anim(scope_gen, tile, static_sig),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_latest_anim(scope_gen, tile, static_sig),
        }
    }

    fn insert(&mut self, key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        match self {
            SplitCacheRef::Direct(c) => c.insert(key, buf),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, buf),
        }
    }

    fn insert_anim_accepted(&mut self, static_sig: [u8; 32], key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        match self {
            SplitCacheRef::Direct(c) => c.insert_anim_accepted(static_sig, key, buf),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert_anim_accepted(static_sig, key, buf),
        }
    }
}

/// Optional dynamic overlay inputs for composing one `260×260` tile.
pub struct TileComposeParams<'a> {
    pub index: &'a WorldSceneIndex,
    pub tile: TileKey,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub elapsed_ms: u64,
    pub previews: &'a [SharedStroke],
    pub live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    pub allow_parallel_brush: bool,
    pub cancel: Option<&'a AtomicBool>,
}

/// Directly compose one `260×260` world tile in exact `(DeviceId, created_revision)` order.
/// Uses `DynamicSplitCache` automatically when any overlapping device has live/peer previews
/// or animated `SharedMedia` (Codex Correction #3), with clean single-pass fallback if cache is full.
pub fn compose_world_tile(
    params: &TileComposeParams<'_>,
    split_cache: Option<&mut DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Direct), false, resolve_media)
}

/// Thread-safe counterpart of `compose_world_tile` sharing a `Mutex<DynamicSplitCache>`
/// across parallel dynamic-tile workers (acquires the lock only for brief `get`/`insert`).
pub fn compose_world_tile_shared(
    params: &TileComposeParams<'_>,
    split_cache: Option<&std::sync::Mutex<DynamicSplitCache>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Shared), false, resolve_media)
}

/// UI-thread live-brush composition helper: reuses the last valid cached animated-media
/// layer from `DynamicSplitCache` when an animation tick misses so animated-media recomposition
/// stays off the UI thread even while actively drawing over animated media.
pub(crate) fn compose_world_tile_shared_prefer_cached_anim(
    params: &TileComposeParams<'_>,
    split_cache: Option<&std::sync::Mutex<DynamicSplitCache>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Shared), true, resolve_media)
}

/// Cached committed RGBA8 tile passed into non-blocking UI-thread live-brush composition so
/// cold tiles never block the UI thread rasterizing thousands of committed strokes.
#[derive(Clone, Copy)]
pub struct LiveColdBase<'a> {
    pub rgba8: Option<&'a [u8]>,
    pub is_exact_anim: bool,
    pub is_exact_static: bool,
}

/// UI-thread non-blocking live-brush composition:
/// - Fast path A: associative `SrcOver` (`Normal`/`Dissolve`, non-`Behind`) or `erase: true`
///   (`lerp(base, WHITE, e)`) with no other peer previews composites directly onto `base.rgba8`
///   in `~0.1 ms` regardless of `DeviceId` (exact shared-paper order when `is_exact_static`, or
///   immediate non-white provisional preview while the static tile finishes off-thread; zero
///   `DynamicSplitCache` churn).
/// - Fast path B: when all required `DynamicSplitCache` split bands are warm, runs bit-exact
///   `[f32; 4]` chronological shared-paper composition in `~0.5–1.5 ms`.
/// - Cold path C: never rasterizes committed static bands on the UI thread; returns an immediate
///   non-blocking preview (`used_cold_split_fallback = true`) using the best non-white base while
///   `WarmSplitBands` populates the exact `[f32; 4]` bands off-thread.
pub(crate) fn compose_world_tile_nonblocking_live(
    params: &TileComposeParams<'_>,
    local_stroke_id: StrokeId,
    base: LiveColdBase<'_>,
    split_cache: &std::sync::Mutex<DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_chronological_plan(params.index, &query, tile_rect, params.previews)?;
    let device_layers = count_distinct_devices(&plan.items);
    let any_committed = plan.items.iter().any(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let base_is_exact_static = base.is_exact_static || (!any_committed && base.rgba8.is_none());
    let Some(local_shared) = params.previews.iter().find(|p| p.visible && p.stroke.id == local_stroke_id) else {
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    };
    let has_other_previews = plan
        .items
        .iter()
        .any(|(_, item)| matches!(item, PlanItem::PreviewStroke(pidx) if params.previews.get(*pidx).is_some_and(|p| p.stroke.id != local_stroke_id)));
    let is_fast_path_a =
        local_shared.stroke.erase
            || local_shared.stroke.brush.as_deref().is_none_or(|b| {
                !b.behind && matches!(b.mode, photocraft_scene::brush::BrushBlendMode::Normal | photocraft_scene::brush::BrushBlendMode::Dissolve)
            });
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews);

    // Exact no-op erase only when no committed, peer, or unmerged handoff/fallback content exists on this tile.
    if local_shared.stroke.erase && !any_committed && !has_other_previews {
        if base.is_exact_static
            && let Some(base_bytes) = base.rgba8
        {
            return Ok(TileComposeResult {
                rgba8: base_bytes.to_vec(),
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
        if base.rgba8.is_none() {
            return Ok(TileComposeResult {
                rgba8: vec![255u8; TILE_PIXELS * 4],
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
    }

    // Fast Path A: live stroke is chronologically newest with no overlapping peer previews, and
    // is either pure SrcOver (Normal/Dissolve, !behind) or shared-paper Erase (`lerp(base, WHITE, e)`).
    // Works universally regardless of DeviceId without touching `DynamicSplitCache`.
    if is_fast_path_a && !has_other_previews {
        let base_bytes = base.rgba8.unwrap_or(&[]);
        let rgba8 = if local_shared.stroke.erase {
            composite_live_erase_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
        } else {
            composite_live_stroke_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
        };
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 1,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    }

    // Check if all required `DynamicSplitCache` bands are already warm (or tile has no committed items).
    let (cache_disabled, bands_warm) = {
        let guard = split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let disabled = guard.max_bytes() < BAND_BYTES;
        let warm = !any_committed || all_required_split_bands_warm(params, &plan, &guard);
        (disabled, warm)
    };
    if cache_disabled || bands_warm {
        return compose_world_tile_inner(params, Some(SplitCacheRef::Shared(split_cache)), true, resolve_media);
    }

    // Cold tile requiring split-band isolation (non-SrcOver / Behind / peer previews):
    // NEVER rasterize committed strokes on UI thread! Show immediate non-blocking preview
    // while `WarmSplitBands` populates the exact `[f32; 4]` bands off-thread.
    let base_bytes = base.rgba8.unwrap_or(&[]);
    let rgba8 = if local_shared.stroke.erase {
        composite_live_erase_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
    } else {
        composite_live_stroke_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
    };
    Ok(TileComposeResult {
        rgba8,
        pending_assets: BTreeSet::new(),
        device_layers,
        rendered_objects: 1,
        cancelled: false,
        used_stale_anim_cache: !base.is_exact_anim,
        used_cold_split_fallback: true,
        used_stale_base: !base_is_exact_static,
    })
}

/// Populate `DynamicSplitCache` transparent ink-layer static prefix and animated-media bands
/// off-thread so live drawing with non-`SrcOver` / `Behind` / peer previews hits warm bands.
pub(crate) fn warm_dynamic_split_bands(
    params: &TileComposeParams<'_>,
    _split_devices: &[DeviceId],
    split_cache: &std::sync::Mutex<DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(false);
    }
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_chronological_plan(params.index, &query, tile_rect, &[])?;
    if plan.items.is_empty() {
        return Ok(true);
    }
    let mut cache_ref = SplitCacheRef::Shared(split_cache);
    let mut used_stale = false;
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let out = compose_with_dynamic_splits(
        params,
        &plan,
        &mut cache_ref,
        false,
        &mut used_stale,
        &mut pending_assets,
        &mut rendered_objects,
        &mut brush_work,
        resolve_media,
    )?;
    Ok(!out.is_empty() && !params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)))
}

fn all_required_split_bands_warm(params: &TileComposeParams<'_>, plan: &TilePlan, cache: &DynamicSplitCache) -> bool {
    let accepted_end = plan.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let accepted_items = plan.items.get(..accepted_end).unwrap_or_default();
    if accepted_items.is_empty() {
        return true;
    }
    if plan.earliest_anim_rev.is_some() {
        let exact_key =
            SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_accepted_anim(params.index, accepted_items, params.elapsed_ms) };
        let static_sig = hash_accepted_static_sig(params.index, accepted_items);
        return cache.contains_key(&exact_key) || cache.has_latest_anim(params.scope_gen, params.tile, static_sig);
    }
    let key0 = SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_static_run(params.index, 0, accepted_items) };
    cache.contains_key(&key0)
}

#[inline]
fn dither_noise(wx: i128, wy: i128, lod: u8) -> f32 {
    const DITHER_SALT: u64 = 0x0000_6469_7468_6572;
    let mut h = (wx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (wy as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= ((wx >> 64) as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= ((wy >> 64) as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= u64::from(lod).wrapping_mul(0x517C_C1B7_2722_0A95) ^ DITHER_SALT;
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    ((h >> 40) as f32) * (1.0 / 16_777_216.0)
}

fn composite_live_erase_onto_rgba8(
    tile: TileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Result<Vec<u8>> {
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] };
    let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let erase_px = |px: usize, py: usize, e: f32, out: &mut [u8]| {
        if px >= SIDE || py >= SIDE || e <= 0.0 {
            return;
        }
        let e = e.clamp(0.0, 1.0);
        let inv = 1.0 - e;
        let off = (py * SIDE + px) * 4;
        let Some(slot) = out.get_mut(off..off + 4) else { return };
        let dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(slot[3]) / 255.0];
        let d = if all_aliased {
            0.0
        } else {
            let wx = base_wx.wrapping_add(px as i128);
            let wy = base_wy.wrapping_add(py as i128);
            (dither_noise(wx, wy, tile.lod) - 0.5) / 255.0
        };
        let a = (((dst[3] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[0] = ((((dst[0] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[1] = ((((dst[1] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[2] = ((((dst[2] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[3] = a;
    };

    if stroke.brush.is_some() {
        let owned;
        let raster = if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            live_raster
        } else {
            let mut work = 0u64;
            let Some(r) = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? else {
                return Ok(out);
            };
            owned = r;
            &owned
        };
        let stride = WORLD_BRUSH_TILE as usize;
        let direct_premul = raster.is_direct_premul();
        for bt in &raster.tiles {
            if let Some((src, k)) = bt.uniform_pixel {
                let e = if direct_premul { src[3] } else { k * src[3] };
                if e <= 0.0 {
                    continue;
                }
                for ly in 0..bt.height as usize {
                    let py = bt.y0 as usize + ly;
                    for lx in 0..bt.width as usize {
                        erase_px(bt.x0 as usize + lx, py, e, &mut out);
                    }
                }
                continue;
            }
            for ly in 0..bt.height as usize {
                let py = bt.y0 as usize + ly;
                for lx in 0..bt.width as usize {
                    let ti = ly * stride + lx;
                    let e = if direct_premul {
                        bt.pixels.get(ti).map_or(0.0, |s| s[3])
                    } else {
                        let k = bt.mask.get(ti).copied().unwrap_or(0.0);
                        let sa = bt.pixels.get(ti).map_or(0.0, |s| s[3]);
                        k * sa
                    };
                    if e > 0.0 {
                        erase_px(bt.x0 as usize + lx, py, e, &mut out);
                    }
                }
            }
        }
        return Ok(out);
    }

    if let Some(cov) = compute_legacy_stroke_coverage(stroke, tile)? {
        for py in 0..SIDE {
            let row = py * SIDE;
            for px in 0..SIDE {
                let c = cov.get(row + px).copied().unwrap_or(0.0);
                if c > 0.0 {
                    erase_px(px, py, c, &mut out);
                }
            }
        }
    }
    Ok(out)
}

fn composite_live_stroke_onto_rgba8(
    tile: TileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Result<Vec<u8>> {
    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            return Ok(composite_brush_onto_rgba8_tile(tile, live_raster, base_rgba8, all_aliased));
        }
        let mut work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? {
            return Ok(composite_brush_onto_rgba8_tile(tile, &raster, base_rgba8, all_aliased));
        }
        return Ok(if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] });
    }
    // Legacy non-brush polyline live stroke: rasterize only this single stroke and SrcOver onto base.
    let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
    if !rasterize_legacy_stroke_in_tile(stroke, tile, &mut layer)? {
        return Ok(if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] });
    }
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 {
        base_rgba8
            .chunks_exact(4)
            .map(|c| [f32::from(c[0]) / 255.0, f32::from(c[1]) / 255.0, f32::from(c[2]) / 255.0, f32::from(c[3]) / 255.0])
            .collect::<Vec<_>>()
    } else {
        vec![[1.0f32; 4]; TILE_PIXELS]
    };
    src_over_layer(&mut out, &layer);
    Ok(pack_world_tile_rgba8(tile, &out, all_aliased))
}

fn compose_world_tile_inner(
    params: &TileComposeParams<'_>,
    mut split_cache: Option<SplitCacheRef<'_>>,
    prefer_cached_anim: bool,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_chronological_plan(params.index, &query, tile_rect, params.previews)?;
    if plan.items.is_empty() {
        return Ok(TileComposeResult {
            rgba8: vec![255u8; TILE_PIXELS * 4],
            pending_assets: BTreeSet::new(),
            device_layers: 0,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: false,
            used_cold_split_fallback: false,
            used_stale_base: false,
        });
    }

    let device_layers = count_distinct_devices(&plan.items);
    let any_dynamic = plan.has_preview || plan.earliest_anim_rev.is_some();
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut used_stale_anim_cache = false;

    let layer = if !any_dynamic || split_cache.is_none() {
        let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
        let ok = run_plan_items(params, &plan.items, &mut layer, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
        if !ok {
            return Ok(cancelled_result());
        }
        layer
    } else if let Some(cache) = split_cache.as_mut() {
        compose_with_dynamic_splits(
            params,
            &plan,
            cache,
            prefer_cached_anim,
            &mut used_stale_anim_cache,
            &mut pending_assets,
            &mut rendered_objects,
            &mut brush_work,
            resolve_media,
        )?
    } else {
        vec![[0.0f32; 4]; TILE_PIXELS]
    };

    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
    src_over_layer(&mut output, &layer);
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews);
    let rgba8 = pack_world_tile_rgba8(params.tile, &output, all_aliased);
    Ok(TileComposeResult {
        rgba8,
        pending_assets,
        device_layers,
        rendered_objects,
        cancelled: false,
        used_stale_anim_cache,
        used_cold_split_fallback: false,
        used_stale_base: false,
    })
}

fn cancelled_result() -> TileComposeResult {
    TileComposeResult {
        rgba8: Vec::new(),
        pending_assets: BTreeSet::new(),
        device_layers: 0,
        rendered_objects: 0,
        cancelled: true,
        used_stale_anim_cache: false,
        used_cold_split_fallback: false,
        used_stale_base: false,
    }
}

fn is_tile_all_aliased(index: &WorldSceneIndex, query: &TileQuery, previews: &[SharedStroke]) -> bool {
    let mut has_any_brush = false;
    for &obj in &query.direct {
        if let SceneObject::Stroke(id) = obj
            && let Some(shared) = index.world().strokes.get(&id)
            && let Some(b) = shared.stroke.brush.as_deref()
        {
            has_any_brush = true;
            if !b.aliased {
                return false;
            }
        }
    }
    for p in previews {
        if let Some(b) = p.stroke.brush.as_deref() {
            has_any_brush = true;
            if !b.aliased {
                return false;
            }
        }
    }
    has_any_brush
}

fn count_distinct_devices(items: &[(ChronologicalKey, PlanItem)]) -> usize {
    let mut devs = BTreeSet::new();
    let mut has_summary = false;
    for (ckey, _) in items {
        if let Some(d) = ckey.device {
            devs.insert(d);
        } else {
            has_summary = true;
        }
    }
    devs.len().max(usize::from(has_summary))
}

fn build_chronological_plan(index: &WorldSceneIndex, query: &TileQuery, tile_rect: WorldRect, previews: &[SharedStroke]) -> Result<TilePlan> {
    let mut items: Vec<(ChronologicalKey, PlanItem)> = Vec::with_capacity(query.direct.len() + query.summaries.len() + previews.len());
    let mut direct_revs: Vec<(u64, WorldRect)> = Vec::with_capacity(query.direct.len());
    let mut earliest_anim_rev: Option<u64> = None;

    for &obj in &query.direct {
        let Some(entry) = index.entry(obj) else { continue };
        match obj {
            SceneObject::Stroke(id) => {
                items.push((ChronologicalKey::stroke(entry.created_rev, entry.device, id), PlanItem::DirectStroke(id)));
                direct_revs.push((entry.created_rev, entry.rect));
            }
            SceneObject::Media(id) => {
                if let Some(m) = index.world().media.get(&id)
                    && m.media.frames.len() > 1
                {
                    earliest_anim_rev = Some(earliest_anim_rev.map_or(entry.created_rev, |prev| prev.min(entry.created_rev)));
                }
                items.push((ChronologicalKey::media(entry.created_rev, entry.device, id), PlanItem::DirectMedia(id)));
                direct_revs.push((entry.created_rev, entry.rect));
            }
        }
    }

    for (skey, epoch) in &query.summaries {
        let srect = skey.world_rect();
        let mut splits = Vec::new();
        for &(rev, drect) in &direct_revs {
            if rev > epoch.min_rev && rev < epoch.max_rev && drect.intersects(&srect) {
                splits.push(rev);
            }
        }
        if splits.is_empty() {
            items.push((ChronologicalKey::summary(epoch.min_rev, *skey), PlanItem::Summary(*skey, epoch.clone())));
        } else {
            splits.sort_unstable();
            splits.dedup();
            for sub_epoch in index.split_summary_epochs(*skey, &splits) {
                items.push((ChronologicalKey::summary(sub_epoch.min_rev, *skey), PlanItem::Summary(*skey, sub_epoch)));
            }
        }
    }

    let preview_base_rev = index
        .world()
        .revision
        .max(index.world().strokes.values().map(|s| s.created_revision).max().unwrap_or(0))
        .max(index.world().media.values().map(|m| m.created_revision).max().unwrap_or(0))
        .saturating_add(1);
    let mut has_preview = false;
    for (pidx, shared) in previews.iter().enumerate() {
        if !shared.visible || index.world().strokes.contains_key(&shared.stroke.id) {
            continue;
        }
        let rect = stroke_world_rect(&shared.stroke).map_err(|e| err(e.to_string()))?;
        if !rect.intersects(&tile_rect) {
            continue;
        }
        has_preview = true;
        let rev = preview_base_rev.max(shared.created_revision);
        items.push((ChronologicalKey::preview(rev, shared.device, shared.stroke.id), PlanItem::PreviewStroke(pidx)));
    }

    items.sort_by_key(|(k, _)| *k);
    Ok(TilePlan { items, has_preview, earliest_anim_rev })
}

#[allow(clippy::too_many_arguments)]
fn compose_with_dynamic_splits(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(Vec::new());
    }
    let accepted_end = plan.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let accepted_items = plan.items.get(..accepted_end).unwrap_or_default();
    let preview_items = plan.items.get(accepted_end..).unwrap_or_default();

    let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
    let static_sig =
        if plan.earliest_anim_rev.is_some() && !accepted_items.is_empty() { Some(hash_accepted_static_sig(params.index, accepted_items)) } else { None };
    let anim_accepted_key = if plan.earliest_anim_rev.is_some() && !accepted_items.is_empty() {
        Some(SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_accepted_anim(params.index, accepted_items, params.elapsed_ms) })
    } else {
        None
    };

    if let Some(ref key) = anim_accepted_key
        && let Some(hit) = cache.get(key)
    {
        layer.copy_from_slice(&hit);
    } else if prefer_cached_anim
        && let Some(sig) = static_sig
        && let Some(stale_hit) = cache.get_latest_anim(params.scope_gen, params.tile, sig)
    {
        // Keep the last valid cached animation frame on the UI thread while live-drawing so
        // animated-media recomposition stays strictly off the UI thread; the caller schedules
        // a background dynamic tile job to warm the new animation frame into DynamicSplitCache.
        layer.copy_from_slice(&stale_hit);
        *used_stale_anim_cache = true;
    } else if !accepted_items.is_empty() {
        let first_dyn = accepted_items.iter().position(|(_, item)| is_dynamic_accepted(params.index, item)).unwrap_or(accepted_items.len());
        let prefix_items = accepted_items.get(..first_dyn).unwrap_or_default();
        let suffix_items = accepted_items.get(first_dyn..).unwrap_or_default();
        let mut accepted_pending = BTreeSet::new();

        // Band 0: initialized to transparent `[0.0; 4]`, safe for all static item types
        // (including Erase, Behind, and non-Normal blend modes) because nothing precedes it.
        if !prefix_items.is_empty() {
            let key0 = SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_static_run(params.index, 0, prefix_items) };
            if let Some(hit) = cache.get(&key0) {
                layer.copy_from_slice(&hit);
            } else {
                let mut pref_pending = BTreeSet::new();
                let ok = run_plan_items(params, prefix_items, &mut layer, &mut pref_pending, rendered_objects, brush_work, resolve_media)?;
                if !ok {
                    return Ok(Vec::new());
                }
                if pref_pending.is_empty() {
                    cache.insert(key0, Arc::new(layer.clone()));
                } else {
                    accepted_pending.extend(pref_pending);
                }
            }
        }

        // Band k >= 1: ONLY cache associative `is_static_src_over` runs; never cache
        // `erase: true`, `behind: true`, non-`Normal` blend modes, or animated media in Band k >= 1.
        if !suffix_items.is_empty() {
            let ok =
                run_suffix_with_associative_cache(params, suffix_items, &mut layer, cache, &mut accepted_pending, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(Vec::new());
            }
        }

        if let (Some(key), Some(sig)) = (anim_accepted_key, static_sig) {
            if accepted_pending.is_empty() {
                cache.insert_anim_accepted(sig, key, Arc::new(layer.clone()));
            } else {
                pending_assets.extend(accepted_pending);
            }
        } else {
            pending_assets.extend(accepted_pending);
        }
    }

    if !preview_items.is_empty() {
        let ok = run_plan_items(params, preview_items, &mut layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
        if !ok {
            return Ok(Vec::new());
        }
    }
    Ok(layer)
}

fn is_dynamic_accepted(index: &WorldSceneIndex, item: &PlanItem) -> bool {
    matches!(item, PlanItem::DirectMedia(id) if index.world().media.get(id).is_some_and(|m| m.media.frames.len() > 1))
}

fn hash_accepted_static_sig(index: &WorldSceneIndex, accepted_items: &[(ChronologicalKey, PlanItem)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"dyn-accepted-static-v2:");
    hash_items_metadata(&mut h, index, accepted_items);
    *h.finalize().as_bytes()
}

fn hash_accepted_anim(index: &WorldSceneIndex, accepted_items: &[(ChronologicalKey, PlanItem)], elapsed_ms: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"dyn-accepted-anim-v2:");
    hash_items_metadata(&mut h, index, accepted_items);
    for (_, item) in accepted_items {
        if let PlanItem::DirectMedia(id) = item
            && let Some(shared) = index.world().media.get(id)
            && shared.media.frames.len() > 1
        {
            h.update(id.as_str().as_bytes());
            let frame_idx = shared.media.frame_at(elapsed_ms).map_or(usize::MAX, |(idx, _)| idx);
            h.update(&(frame_idx as u64).to_le_bytes());
        }
    }
    *h.finalize().as_bytes()
}

fn is_static_src_over(index: &WorldSceneIndex, item: &PlanItem) -> bool {
    match item {
        PlanItem::DirectStroke(id) => index.world().strokes.get(id).is_some_and(|s| {
            !s.stroke.erase && s.stroke.brush.as_deref().is_none_or(|b| !b.behind && matches!(b.mode, photocraft_scene::brush::BrushBlendMode::Normal))
        }),
        PlanItem::DirectMedia(id) => index.world().media.get(id).is_some_and(|m| m.media.frames.len() <= 1),
        PlanItem::Summary(..) => true,
        PlanItem::PreviewStroke(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_suffix_with_associative_cache(
    params: &TileComposeParams<'_>,
    suffix_items: &[(ChronologicalKey, PlanItem)],
    layer: &mut [[f32; 4]],
    cache: &mut SplitCacheRef<'_>,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    const MIN_CACHEABLE_RUN: usize = 8;
    let mut pos = 0usize;
    let mut band_idx = 1u32;
    while pos < suffix_items.len() {
        if is_static_src_over(params.index, &suffix_items[pos].1) {
            let start = pos;
            while pos < suffix_items.len() && is_static_src_over(params.index, &suffix_items[pos].1) {
                pos += 1;
            }
            let slice = suffix_items.get(start..pos).unwrap_or_default();
            if slice.len() >= MIN_CACHEABLE_RUN {
                let key = SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_static_run(params.index, band_idx, slice) };
                if let Some(hit) = cache.get(&key) {
                    src_over_layer(layer, &hit);
                } else {
                    let mut band = vec![[0.0f32; 4]; TILE_PIXELS];
                    let mut run_pending = BTreeSet::new();
                    let ok = run_plan_items(params, slice, &mut band, &mut run_pending, rendered_objects, brush_work, resolve_media)?;
                    if !ok {
                        return Ok(false);
                    }
                    src_over_layer(layer, &band);
                    if run_pending.is_empty() {
                        cache.insert(key, Arc::new(band));
                    } else {
                        pending_assets.extend(run_pending);
                    }
                }
                band_idx = band_idx.saturating_add(1);
                continue;
            }
            let ok = run_plan_items(params, slice, layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(false);
            }
        } else {
            let slice = suffix_items.get(pos..pos + 1).unwrap_or_default();
            let ok = run_plan_items(params, slice, layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(false);
            }
            pos += 1;
        }
    }
    Ok(true)
}

fn hash_items_metadata(h: &mut blake3::Hasher, index: &WorldSceneIndex, run: &[(ChronologicalKey, PlanItem)]) {
    h.update(&(run.len() as u64).to_le_bytes());
    for (ckey, item) in run {
        h.update(&ckey.created_rev.to_le_bytes());
        h.update(&[ckey.kind_rank]);
        if let Some(dev) = ckey.device {
            h.update(&[1u8]);
            h.update(dev.as_str().as_bytes());
        } else {
            h.update(&[0u8]);
        }
        h.update(&ckey.object_id);
        match item {
            PlanItem::DirectStroke(id) => {
                h.update(&[1u8]);
                h.update(id.as_str().as_bytes());
                let changed_rev = index.entry(SceneObject::Stroke(*id)).map_or(0, |e| e.changed_rev);
                h.update(&changed_rev.to_le_bytes());
            }
            PlanItem::DirectMedia(id) => {
                h.update(&[2u8]);
                h.update(id.as_str().as_bytes());
                let changed_rev = index.entry(SceneObject::Media(*id)).map_or(0, |e| e.changed_rev);
                h.update(&changed_rev.to_le_bytes());
            }
            PlanItem::Summary(skey, epoch) => {
                h.update(&[3u8, skey.level]);
                h.update(&skey.cx.to_le_bytes());
                h.update(&skey.cy.to_le_bytes());
                h.update(&epoch.min_rev.to_le_bytes());
                h.update(&epoch.max_rev.to_le_bytes());
                h.update(&epoch.object_count.to_le_bytes());
                for &(idx, px) in &epoch.cells {
                    h.update(&[idx]);
                    for ch in px {
                        h.update(&ch.to_bits().to_le_bytes());
                    }
                }
            }
            PlanItem::PreviewStroke(_) => {
                h.update(&[4u8]);
            }
        }
    }
}

fn hash_static_run(index: &WorldSceneIndex, band_index: u32, run: &[(ChronologicalKey, PlanItem)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"static-run-v2:");
    h.update(&band_index.to_le_bytes());
    hash_items_metadata(&mut h, index, run);
    *h.finalize().as_bytes()
}

fn run_plan_items(
    params: &TileComposeParams<'_>,
    items: &[(ChronologicalKey, PlanItem)],
    layer: &mut [[f32; 4]],
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    for (step, (_, item)) in items.iter().enumerate() {
        if (step % CANCEL_STROKE_STRIDE) == 0 && params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        match item {
            PlanItem::DirectStroke(id) => {
                if let Some(shared) = params.index.world().strokes.get(id) {
                    composite_stroke_in_tile(
                        &shared.stroke,
                        params.tile,
                        params.live_brush,
                        params.allow_parallel_brush,
                        params.cancel,
                        brush_work,
                        layer,
                        rendered_objects,
                    )?;
                }
            }
            PlanItem::PreviewStroke(pidx) => {
                if let Some(shared) = params.previews.get(*pidx) {
                    composite_stroke_in_tile(
                        &shared.stroke,
                        params.tile,
                        params.live_brush,
                        params.allow_parallel_brush,
                        params.cancel,
                        brush_work,
                        layer,
                        rendered_objects,
                    )?;
                }
            }
            PlanItem::DirectMedia(id) => {
                if let Some(shared) = params.index.world().media.get(id) {
                    composite_media_in_tile(shared, params.tile, params.elapsed_ms, pending_assets, resolve_media, layer, rendered_objects)?;
                }
            }
            PlanItem::Summary(skey, epoch) => {
                composite_summary_in_tile(*skey, epoch, params.tile, layer);
                *rendered_objects = rendered_objects.saturating_add(1);
            }
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn composite_stroke_in_tile(
    stroke: &Stroke,
    tile: TileKey,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    allow_parallel: bool,
    cancel: Option<&AtomicBool>,
    brush_work: &mut u64,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            composite_brush_onto_layer(live_raster, layer, TILE_PHYSICAL, |_| {});
            *rendered_objects = rendered_objects.saturating_add(1);
            return Ok(());
        }
        // Per-tile generous budget: a 260×260 tile caps individual dab coverage to 67,600 samples,
        // so even 10,000 stacked strokes stay bounded while respecting cancellation.
        let mut local_work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, tile, &mut local_work, MAX_BRUSH_WORK_SAMPLES, allow_parallel, cancel)? {
            *brush_work = brush_work.saturating_add(local_work);
            composite_brush_onto_layer(&raster, layer, TILE_PHYSICAL, |_| {});
            *rendered_objects = rendered_objects.saturating_add(1);
        }
    } else if rasterize_legacy_stroke_in_tile(stroke, tile, layer)? {
        *rendered_objects = rendered_objects.saturating_add(1);
    }
    Ok(())
}

/// Exact tile-space antialiased round-capsule rasterizer for legacy (`brush: None`) strokes.
/// Handles both normal scale and `10^24×` deep-zoom ancestor strokes cleanly in `106`-bit `Double`.
fn compute_legacy_stroke_coverage(stroke: &Stroke, tile: TileKey) -> Result<Option<Vec<f32>>> {
    if stroke.points.is_empty() {
        return Ok(None);
    }
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let anchor_unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
    let pt_d = Double::integer(pt);
    let scale = Double::integer(anchor_unit).div(pt_d).value();
    if !scale.is_finite() || scale <= 0.0 {
        return Ok(None);
    }
    let width = stroke.width * scale;
    if !width.is_finite() || width <= 0.0 {
        return Ok(None);
    }

    let worlds: Vec<photocraft_scene::Point> =
        stroke.points.iter().map(|p| coordinates::point(&stroke.anchor, *p)).collect::<std::result::Result<_, _>>().map_err(|e| err(e.to_string()))?;

    let mut cov = vec![0.0f32; TILE_PIXELS];
    let mut touched = false;

    if width > 2048.0 {
        // High-precision `Double` path for hugely magnified ancestor strokes (depths 6..12 inside depth 0).
        let radius = Double::integer(anchor_unit).mul(Double::scalar(stroke.width * 0.5)).div(pt_d);
        if worlds.len() == 1 {
            if let Some(&w0) = worlds.first() {
                touched |= raster_huge_capsule(w0, w0, ox, oy, pt_d, radius, &mut cov);
            }
        } else {
            for pair in worlds.windows(2) {
                if let [a, b] = pair {
                    touched |= raster_huge_capsule(*a, *b, ox, oy, pt_d, radius, &mut cov);
                }
            }
        }
    } else {
        let pts: Vec<[f64; 2]> =
            worlds.iter().map(|w| [Double::integer(w.x.0 - ox).div(pt_d).value(), Double::integer(w.y.0 - oy).div(pt_d).value()]).collect();
        let outer = if width < 1.0 { 1.0 } else { width * 0.5 + 0.5 };
        let sub_scale = if width < 1.0 { width } else { 1.0 };
        if pts.len() == 1 {
            if let Some(&p) = pts.first() {
                touched |= raster_capsule_f64(p, p, outer, sub_scale, &mut cov);
            }
        } else {
            for pair in pts.windows(2) {
                if let [a, b] = pair {
                    touched |= raster_capsule_f64(*a, *b, outer, sub_scale, &mut cov);
                }
            }
        }
    }

    Ok(touched.then_some(cov))
}

fn rasterize_legacy_stroke_in_tile(stroke: &Stroke, tile: TileKey, layer: &mut [[f32; 4]]) -> Result<bool> {
    let Some(cov) = compute_legacy_stroke_coverage(stroke, tile)? else {
        return Ok(false);
    };
    let color = stroke.color.rgba;
    for (dst, &c) in layer.iter_mut().zip(&cov) {
        if c <= 0.0 {
            continue;
        }
        if stroke.erase {
            let inv = 1.0 - c;
            for ch in dst.iter_mut() {
                *ch *= inv;
            }
        } else {
            let a = (c * color[3]).clamp(0.0, 1.0);
            let inv = 1.0 - a;
            dst[0] = color[0] * a + dst[0] * inv;
            dst[1] = color[1] * a + dst[1] * inv;
            dst[2] = color[2] * a + dst[2] * inv;
            dst[3] = a + dst[3] * inv;
        }
    }
    Ok(true)
}

fn raster_capsule_f64(a: [f64; 2], b: [f64; 2], outer: f64, sub_scale: f64, cov: &mut [f32]) -> bool {
    let min_x = (a[0].min(b[0]) - outer).floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let max_x = (a[0].max(b[0]) + outer).ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let min_y = (a[1].min(b[1]) - outer).floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let max_y = (a[1].max(b[1]) + outer).ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if min_x >= max_x || min_y >= max_y {
        return false;
    }
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    let outer2 = outer * outer;
    let mut touched = false;
    for py in min_y..max_y {
        let y = py as f64 + 0.5;
        let row = py * SIDE;
        for px in min_x..max_x {
            let x = px as f64 + 0.5;
            let d2 = if len2 <= 1e-18 {
                let rx = x - a[0];
                let ry = y - a[1];
                rx * rx + ry * ry
            } else {
                let t = (((x - a[0]) * dx + (y - a[1]) * dy) / len2).clamp(0.0, 1.0);
                let rx = x - (a[0] + dx * t);
                let ry = y - (a[1] + dy * t);
                rx * rx + ry * ry
            };
            if d2 >= outer2 {
                continue;
            }
            let c = ((outer - d2.sqrt()).clamp(0.0, 1.0) * sub_scale) as f32;
            if let Some(slot) = cov.get_mut(row + px)
                && c > *slot
            {
                *slot = c;
                touched = true;
            }
        }
    }
    touched
}

/// Exact `106`-bit `Double` capsule distance against a `260×260` tile for huge ancestor strokes.
fn raster_huge_capsule(wa: photocraft_scene::Point, wb: photocraft_scene::Point, ox: i128, oy: i128, pt_d: Double, radius: Double, cov: &mut [f32]) -> bool {
    let ax = Double::integer(wa.x.0 - ox).div(pt_d);
    let ay = Double::integer(wa.y.0 - oy).div(pt_d);
    let bx = Double::integer(wb.x.0 - ox).div(pt_d);
    let by = Double::integer(wb.y.0 - oy).div(pt_d);
    let dx = bx.sub(ax);
    let dy = by.sub(ay);
    let len2 = dx.mul(dx).add(dy.mul(dy));
    let len_val = len2.value();

    let dist_at = |x: f64, y: f64| -> f64 {
        let px = Double::scalar(x);
        let py = Double::scalar(y);
        let (rx, ry) = if len_val <= 1e-18 {
            (px.sub(ax), py.sub(ay))
        } else {
            let num = px.sub(ax).mul(dx).add(py.sub(ay).mul(dy));
            let t = num.div(len2).value().clamp(0.0, 1.0);
            let td = Double::scalar(t);
            (px.sub(ax.add(dx.mul(td))), py.sub(ay.add(dy.mul(td))))
        };
        let d2 = rx.mul(rx).add(ry.mul(ry)).value();
        if d2 <= 0.0 { 0.0 } else { d2.sqrt() }
    };

    let r_val = radius.value();
    let s = f64::from(TILE_PHYSICAL);
    let c0 = dist_at(0.5, 0.5);
    let c1 = dist_at(s - 0.5, 0.5);
    let c2 = dist_at(0.5, s - 0.5);
    let c3 = dist_at(s - 0.5, s - 0.5);
    let max_c = c0.max(c1).max(c2).max(c3);
    let min_c = c0.min(c1).min(c2).min(c3);
    if max_c <= r_val - 1.0 {
        // Entire `260×260` tile lies strictly inside the convex capsule core.
        cov.fill(1.0);
        return true;
    }
    // Conservative reject if tile diagonal cannot reach the capsule boundary.
    let tile_diag = s * std::f64::consts::SQRT_2;
    if min_c >= r_val + tile_diag + 2.0 {
        return false;
    }

    let outer = r_val + 0.5;
    let mut touched = false;
    for py in 0..SIDE {
        let y = py as f64 + 0.5;
        let row = py * SIDE;
        for px in 0..SIDE {
            let d = dist_at(px as f64 + 0.5, y);
            if d >= outer {
                continue;
            }
            let c = (outer - d).clamp(0.0, 1.0) as f32;
            if let Some(slot) = cov.get_mut(row + px)
                && c > *slot
            {
                *slot = c;
                touched = true;
            }
        }
    }
    touched
}

fn composite_media_in_tile(
    shared: &SharedMedia,
    tile: TileKey,
    elapsed_ms: u64,
    pending_assets: &mut BTreeSet<AssetHash>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    let media = &shared.media;
    let (_, descriptor) = media.frame_at(elapsed_ms).map_err(|e| err(e.to_string()))?;
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let p0 = coordinates::point(&media.anchor, media.offset).map_err(|e| err(e.to_string()))?;
    let p1 = coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(|e| err(e.to_string()))?;
    let start_x = Double::integer(p0.x.0 - ox).div(pt_d).value();
    let start_y = Double::integer(p0.y.0 - oy).div(pt_d).value();
    let end_x = Double::integer(p1.x.0 - ox).div(pt_d).value();
    let end_y = Double::integer(p1.y.0 - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return Ok(());
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return Ok(());
    }

    let Some(frame) = resolve_media(descriptor)? else {
        pending_assets.insert(descriptor.hash);
        return Ok(());
    };
    if frame.width == 0 || frame.height == 0 {
        return Ok(());
    }

    for py in y0..y1 {
        let v = (py as f64 + 0.5 - start_y) / size_y;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let sy = ((v * f64::from(frame.height)).floor() as usize).min(frame.height.saturating_sub(1) as usize);
        let row_base = py * SIDE;
        let src_row = sy.saturating_mul(frame.width as usize);
        for px in x0..x1 {
            let u = (px as f64 + 0.5 - start_x) / size_x;
            if !(0.0..1.0).contains(&u) {
                continue;
            }
            let sx = ((u * f64::from(frame.width)).floor() as usize).min(frame.width.saturating_sub(1) as usize);
            let off = src_row.saturating_add(sx).saturating_mul(4);
            let Some(src) = frame.rgba.get(off..off + 4) else { continue };
            let a = f32::from(src[3]) / 255.0;
            if a <= 0.0 {
                continue;
            }
            let inv = 1.0 - a;
            if let Some(dst) = layer.get_mut(row_base + px) {
                dst[0] = f32::from(src[0]) / 255.0 * a + dst[0] * inv;
                dst[1] = f32::from(src[1]) / 255.0 * a + dst[1] * inv;
                dst[2] = f32::from(src[2]) / 255.0 * a + dst[2] * inv;
                dst[3] = a + dst[3] * inv;
            }
        }
    }
    *rendered_objects = rendered_objects.saturating_add(1);
    Ok(())
}

fn composite_summary_in_tile(skey: SummaryKey, epoch: &SummaryEpoch, tile: TileKey, layer: &mut [[f32; 4]]) {
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_f = pt as f64;
    if pt_f <= 0.0 {
        return;
    }
    for &(sub_idx, px) in &epoch.cells {
        if px[3] <= 0.0 {
            continue;
        }
        let rect = skey.subcell_rect(sub_idx);
        let sx0 = ((rect.min_x - ox) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sy0 = ((rect.min_y - oy) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sx1 = ((rect.max_x - ox) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sy1 = ((rect.max_y - oy) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        let ix0 = sx0.floor() as usize;
        let ix1 = (sx1.ceil() as usize).min(SIDE);
        let iy0 = sy0.floor() as usize;
        let iy1 = (sy1.ceil() as usize).min(SIDE);
        for py in iy0..iy1 {
            let oy_frac = (sy1.min((py + 1) as f64) - sy0.max(py as f64)).clamp(0.0, 1.0) as f32;
            let row = py * SIDE;
            for pxx in ix0..ix1 {
                let ox_frac = (sx1.min((pxx + 1) as f64) - sx0.max(pxx as f64)).clamp(0.0, 1.0) as f32;
                let w = ox_frac * oy_frac;
                if w <= 0.0 {
                    continue;
                }
                let sa = (px[3] * w).clamp(0.0, 1.0);
                let inv = 1.0 - sa;
                if let Some(dst) = layer.get_mut(row + pxx) {
                    dst[0] = (px[0] * w + dst[0] * inv).clamp(0.0, 1.0);
                    dst[1] = (px[1] * w + dst[1] * inv).clamp(0.0, 1.0);
                    dst[2] = (px[2] * w + dst[2] * inv).clamp(0.0, 1.0);
                    dst[3] = (sa + dst[3] * inv).clamp(0.0, 1.0);
                }
            }
        }
    }
}

#[inline]
fn src_over_layer(dst: &mut [[f32; 4]], src: &[[f32; 4]]) {
    for (d, s) in dst.iter_mut().zip(src) {
        let a = s[3];
        if a <= 0.0 {
            continue;
        }
        let inv = 1.0 - a;
        d[0] = (s[0] + d[0] * inv).clamp(0.0, 1.0);
        d[1] = (s[1] + d[1] * inv).clamp(0.0, 1.0);
        d[2] = (s[2] + d[2] * inv).clamp(0.0, 1.0);
        d[3] = (a + d[3] * inv).clamp(0.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_color::BlendMode;
    use photocraft_paint::presets;
    use photocraft_scene::shared::{AcceptedOp, Edit, OpId, WorldOp, WorldState};
    use photocraft_scene::spatial::select_target_lod;
    use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Viewport};

    use crate::world_brush::to_stroke_brush;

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
    fn append(world: &mut WorldState, writer: u128, action: Edit) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(20_000 + u128::from(rev))).unwrap(),
                    canvas: world.canvas,
                    author: owner(writer),
                    device: dev(writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action,
                },
            })
            .unwrap();
    }
    fn brush_stroke(id: u128, writer: u128, color: [f32; 4], erase: bool, mode: BlendMode, pts: Vec<[f64; 2]>, width: f32) -> Stroke {
        let all = presets::builtin();
        let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = width;
        b.color = [color[0], color[1], color[2], 1.0];
        b.opacity = color[3];
        b.erase = erase;
        b.mode = mode;
        let sb = to_stroke_brush(&b, 1.0, false).unwrap();
        Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(writer),
            revision: 0,
            anchor: RegionKey::default(),
            points: pts,
            width: f64::from(b.size),
            color: Srgba { rgba: b.color },
            erase: b.erase,
            brush: Some(Box::new(sb)),
            samples: None,
        }
    }
    fn tile_px(rgba8: &[u8], lx: usize, ly: usize) -> [u8; 4] {
        let px = lx + TILE_APRON as usize;
        let py = ly + TILE_APRON as usize;
        let off = (py * SIDE + px) * 4;
        [rgba8[off], rgba8[off + 1], rgba8[off + 2], rgba8[off + 3]]
    }

    #[test]
    fn multi_author_chronological_order_and_shared_eraser_undo_restore() {
        for (first_dev, second_dev) in [(1u128, 9u128), (9u128, 1u128)] {
            let mut world = WorldState::new(cid(), owner(0), "Shared Paper".into()).unwrap();
            let s1 = brush_stroke(1, first_dev, [1.0, 0.0, 0.0, 0.5], false, BlendMode::Normal, vec![[30.0, 40.0], [70.0, 40.0]], 20.0);
            let s2 = brush_stroke(2, second_dev, [0.0, 0.0, 1.0, 0.5], false, BlendMode::Normal, vec![[50.0, 20.0], [50.0, 60.0]], 20.0);
            let s3 = brush_stroke(3, first_dev, [0.0, 1.0, 0.0, 0.5], false, BlendMode::Normal, vec![[40.0, 30.0], [60.0, 50.0]], 20.0);
            append(&mut world, first_dev, Edit::AddStroke { stroke: s1 });
            append(&mut world, second_dev, Edit::AddStroke { stroke: s2 });
            append(&mut world, first_dev, Edit::AddStroke { stroke: s3 });

            let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
            let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
            let tile = TileKey::new(lod, 0, 0).unwrap();

            let before_erase_idx = WorldSceneIndex::new(&world).unwrap();
            let before_erase = compose_world_tile(
                &TileComposeParams {
                    index: &before_erase_idx,
                    tile,
                    scope_gen: 1,
                    validated_seq: 1,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                None,
                &mut |_| Ok(None),
            )
            .unwrap();
            // Low-opacity interleaving: green (rev 3) is newest, blue (rev 2) is middle, red (rev 1) is bottom.
            // At intersection (50, 40), green dominates blue which dominates red regardless of DeviceId ordering!
            let center_before = tile_px(&before_erase.rgba8, 50, 40);
            assert!(center_before[1] > center_before[2] && center_before[2] > center_before[0], "unexpected overlap order: {center_before:?}");

            // Author `second_dev` erases across BOTH authors' strokes at (50, 40).
            let erase_id = StrokeId::new(&hex(4)).unwrap();
            let erase = brush_stroke(4, second_dev, [0.0, 0.0, 0.0, 1.0], true, BlendMode::Normal, vec![[50.0, 40.0]], 20.0);
            append(&mut world, second_dev, Edit::AddStroke { stroke: erase });

            let erased_idx = WorldSceneIndex::new(&world).unwrap();
            let erased = compose_world_tile(
                &TileComposeParams {
                    index: &erased_idx,
                    tile,
                    scope_gen: 1,
                    validated_seq: 2,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                None,
                &mut |_| Ok(None),
            )
            .unwrap();
            assert_eq!(tile_px(&erased.rgba8, 50, 40), [255, 255, 255, 255], "shared eraser must reveal white paper under ALL authors");

            // Author `second_dev` runs Undo mine (`SetStrokeVisible { visible: false }`) -> restores all underlying marks!
            append(&mut world, second_dev, Edit::SetStrokeVisible { stroke: erase_id, visible: false });
            let undone_idx = WorldSceneIndex::new(&world).unwrap();
            let undone = compose_world_tile(
                &TileComposeParams {
                    index: &undone_idx,
                    tile,
                    scope_gen: 1,
                    validated_seq: 3,
                    elapsed_ms: 0,
                    previews: &[],
                    live_brush: None,
                    allow_parallel_brush: false,
                    cancel: None,
                },
                None,
                &mut |_| Ok(None),
            )
            .unwrap();
            assert_eq!(undone.rgba8, before_erase.rgba8, "undoing shared eraser must restore all authors' underlying strokes identically");
        }
    }

    #[test]
    fn dynamic_split_cache_ignores_unrelated_validated_seq_and_preserves_band_rules() {
        let mut world = WorldState::new(cid(), owner(0), "Split Cache".into()).unwrap();
        // Band 0: stroke + shared eraser (allowed in Band 0 because Band 0 starts at [0.0; 4]).
        append(
            &mut world,
            1,
            Edit::AddStroke { stroke: brush_stroke(1, 1, [0.9, 0.1, 0.1, 1.0], false, BlendMode::Normal, vec![[20.0, 50.0], [100.0, 50.0]], 20.0) },
        );
        append(&mut world, 2, Edit::AddStroke { stroke: brush_stroke(2, 2, [0.0, 0.0, 0.0, 1.0], true, BlendMode::Normal, vec![[40.0, 50.0]], 14.0) });

        let f1_hash = AssetHash::new(&"a".repeat(64)).unwrap();
        let f2_hash = AssetHash::new(&"b".repeat(64)).unwrap();
        let red_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [200, 30, 30, 255].repeat(4) });
        let blue_frame = Arc::new(RgbaFrame { width: 2, height: 2, rgba: [30, 30, 220, 255].repeat(4) });
        let media = photocraft_scene::shared::MediaPlacement {
            id: MediaId::new(&hex(900)).unwrap(),
            canvas: cid(),
            owner: owner(1),
            anchor: RegionKey::default(),
            offset: [55.0, 35.0],
            width: 30.0,
            height: 30.0,
            looping: true,
            frames: vec![
                MediaFrame { hash: f1_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 },
                MediaFrame { hash: f2_hash, byte_len: 16, width: 2, height: 2, duration_ms: 100 },
            ],
            provenance: photocraft_scene::shared::media::Provenance {
                source: photocraft_scene::shared::media::MediaSource::Canvas { canvas: cid(), media: MediaId::new(&hex(900)).unwrap() },
                source_revision: 1,
                artifact_hash: f1_hash,
                authors: vec![photocraft_scene::shared::media::Credit { profile: owner(1), label: "A1".into() }],
            },
        };
        append(&mut world, 1, Edit::PlaceMedia { media: Box::new(media) });

        // Band 1+: >= 8 static Normal strokes + a Multiply stroke + an Erase stroke in suffix.
        for k in 0..9u128 {
            let y = 30.0 + (k as f64) * 4.0;
            append(
                &mut world,
                2,
                Edit::AddStroke { stroke: brush_stroke(100 + k, 2, [0.1, 0.7, 0.2, 0.8], false, BlendMode::Normal, vec![[60.0, y], [90.0, y]], 8.0) },
            );
        }
        append(
            &mut world,
            1,
            Edit::AddStroke { stroke: brush_stroke(200, 1, [0.3, 0.3, 0.9, 1.0], false, BlendMode::Multiply, vec![[65.0, 40.0], [85.0, 60.0]], 16.0) },
        );
        append(&mut world, 2, Edit::AddStroke { stroke: brush_stroke(201, 2, [0.0, 0.0, 0.0, 0.6], true, BlendMode::Normal, vec![[75.0, 50.0]], 12.0) });

        let index = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let tile = TileKey::new(lod, 0, 0).unwrap();

        let mut cache = DynamicSplitCache::new(4 * BAND_BYTES);
        let mut resolve = |mf: &MediaFrame| -> Result<Option<Arc<RgbaFrame>>> {
            if mf.hash == f1_hash { Ok(Some(Arc::clone(&red_frame))) } else { Ok(Some(Arc::clone(&blue_frame))) }
        };
        let p_seq1 = TileComposeParams {
            index: &index,
            tile,
            scope_gen: 1,
            validated_seq: 1,
            elapsed_ms: 0,
            previews: &[],
            live_brush: None,
            allow_parallel_brush: false,
            cancel: None,
        };
        let direct = compose_world_tile(&p_seq1, None, &mut resolve).unwrap();
        let cached = compose_world_tile(&p_seq1, Some(&mut cache), &mut resolve).unwrap();
        assert_eq!(direct.rgba8, cached.rgba8, "split cache with Band 0 erase + anim + Band 1 + suffix Multiply/Erase must match uncached");
        let used_after_first = cache.used_bytes();
        assert!(used_after_first > 0 && used_after_first <= 4 * BAND_BYTES);

        // Unrelated tile edit bumps `validated_seq = 99`; `SplitBandKey` must STILL hit!
        let query = index.query_tile(tile);
        let plan = build_chronological_plan(&index, &query, tile.physical_rect(), &[]).unwrap();
        let p_seq99 = TileComposeParams { validated_seq: 99, ..p_seq1 };
        assert!(all_required_split_bands_warm(&p_seq99, &plan, &cache), "validated_seq bump on unrelated tile must not bust warm split bands");

        // Eviction bound check: inserting beyond max_bytes evicts LRU without exceeding max_bytes.
        let mut tiny_cache = DynamicSplitCache::new(BAND_BYTES);
        let _ = compose_world_tile(&p_seq1, Some(&mut tiny_cache), &mut resolve).unwrap();
        assert!(tiny_cache.used_bytes() <= BAND_BYTES);
    }
}
