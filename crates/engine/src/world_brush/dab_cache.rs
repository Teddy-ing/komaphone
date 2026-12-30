//! Cross-tile canonical brush-space dab and dab-chunk AABB LRU cache (`SKIP24-01` / `PERF-DZ-01`).
//!
//! `DabGenerator` outputs depend strictly on stroke content (`points`, `samples`, `width`,
//! `color`, `erase`, and `StrokeBrush`) and are 100% invariant across `TileKey`, `lod`, and
//! `Viewport`. Caching generated `(dabs, duals)` alongside tight padded brush-space AABBs per
//! stroke and per `DAB_CHUNK`-dab chunk eliminates redundant dab generation across tiles and
//! rejects hollow interior tiles (even for smoothed/pulled-string/scattered/dual spirals) with
//! 0-LSB bit-exact equivalence to uncached rasterization.

use super::convert::to_generator_settings;
use super::rasterize::{generate_capped_dabs_with_hook, stroke_points_in_brush_space};
use super::{TIP_EDGE_PX, TIP_SHAPE};
use photocraft_paint::{Dab, dynamics::DabGenerator, grid_center};
use photocraft_scene::brush::{BrushDynamic, BrushTip, StrokeBrush};
use photocraft_scene::{Stroke, StrokeId};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex, OnceLock, PoisonError,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Number of dabs grouped into each brush-space chunk AABB.
pub const DAB_CHUNK: usize = 64;

/// Default maximum memory footprint of the cross-tile stroke dab LRU cache (`16 MiB`).
pub const STROKE_DAB_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum number of heavy strokes retained in the cross-tile dab LRU cache.
pub const STROKE_DAB_CACHE_MAX_ENTRIES: usize = 256;

/// Minimum point count for a stroke to qualify for cross-tile dab caching.
pub const STROKE_DAB_CACHE_MIN_POINTS: usize = 48;

/// Minimum generated primary dab count for a stroke to qualify for cross-tile dab caching.
pub const STROKE_DAB_CACHE_MIN_DABS: usize = 128;

/// Finite inverted sentinel AABB `[min_x, min_y, max_x, max_y]` representing zero valid dabs.
pub(super) const EMPTY_AABB: [f64; 4] = [1.0, 1.0, -1.0, -1.0];

/// Content-addressed key for [`StrokeDabCache`]: `(StrokeId, truncated 128-bit BLAKE3 signature)`.
pub type StrokeDabCacheKey = (StrokeId, [u8; 16]);

/// Canonical brush-space dabs and conservative zoom-independent AABBs for one heavy stroke.
#[derive(Clone, Debug)]
pub struct CachedStrokeDabs {
    /// Primary brush-space dabs (capped to `MAX_STROKE_DABS` combined with `duals`).
    pub dabs: Vec<Dab>,
    /// Dual-brush dabs in exact generation order.
    pub duals: Vec<Dab>,
    /// Tight zoom-independent brush-space AABB across all valid primary and dual dabs,
    /// padded conservatively by each dab's exact max tip/dual reach.
    pub dabs_aabb: [f64; 4],
    /// Conservative zoom-independent brush-space AABB for each `DAB_CHUNK`-dab slice of `dabs`.
    pub chunk_aabbs: Vec<[f64; 4]>,
    /// Conservative zoom-independent brush-space AABB for each `DAB_CHUNK`-dab slice of `duals`.
    pub dual_chunk_aabbs: Vec<[f64; 4]>,
}

impl CachedStrokeDabs {
    /// Conservative in-memory byte size of this cached entry for LRU budget accounting.
    pub fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.dabs.capacity().saturating_mul(std::mem::size_of::<Dab>()))
            .saturating_add(self.duals.capacity().saturating_mul(std::mem::size_of::<Dab>()))
            .saturating_add(self.chunk_aabbs.capacity().saturating_mul(std::mem::size_of::<[f64; 4]>()))
            .saturating_add(self.dual_chunk_aabbs.capacity().saturating_mul(std::mem::size_of::<[f64; 4]>()))
    }
}

/// Runtime accounting snapshot for a [`StrokeDabCache`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StrokeDabCacheStats {
    pub entries: usize,
    pub used_bytes: usize,
    pub max_entries: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub bypassed_small: u64,
}

struct CacheSlot {
    value: Arc<CachedStrokeDabs>,
    bytes: usize,
    last_used: u64,
}

struct LruState {
    max_bytes: usize,
    max_entries: usize,
    used_bytes: usize,
    tick: u64,
    entries: HashMap<StrokeDabCacheKey, CacheSlot>,
    lru_order: BTreeMap<u64, StrokeDabCacheKey>,
    hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
}

impl LruState {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            used_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
            lru_order: BTreeMap::new(),
            hits: 0,
            misses: 0,
            inserts: 0,
            evictions: 0,
        }
    }
}

/// Thread-safe, WASM-safe bounded LRU cache of [`CachedStrokeDabs`].
pub struct StrokeDabCache {
    state: Mutex<LruState>,
    bypassed_small: AtomicU64,
}

impl Default for StrokeDabCache {
    fn default() -> Self {
        Self::new()
    }
}

impl StrokeDabCache {
    /// Construct a cache with the default `16 MiB` / `256`-entry limits.
    pub fn new() -> Self {
        Self::with_limits(STROKE_DAB_CACHE_MAX_BYTES, STROKE_DAB_CACHE_MAX_ENTRIES)
    }

    /// Construct a cache with explicit byte and entry bounds (useful for tests).
    pub fn with_limits(max_bytes: usize, max_entries: usize) -> Self {
        Self { state: Mutex::new(LruState::new(max_bytes, max_entries)), bypassed_small: AtomicU64::new(0) }
    }

    /// Drop all cached entries, returning resident usage (`entries`, `used_bytes`) to `0`.
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.entries.clear();
        state.lru_order.clear();
        state.used_bytes = 0;
    }

    /// Read current occupancy and hit/miss/eviction counters.
    pub fn stats(&self) -> StrokeDabCacheStats {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        StrokeDabCacheStats {
            entries: state.entries.len(),
            used_bytes: state.used_bytes,
            max_entries: state.max_entries,
            max_bytes: state.max_bytes,
            hits: state.hits,
            misses: state.misses,
            inserts: state.inserts,
            evictions: state.evictions,
            bypassed_small: self.bypassed_small.load(Ordering::Relaxed),
        }
    }

    pub(super) fn get(&self, key: &StrokeDabCacheKey) -> Option<Arc<CachedStrokeDabs>> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *guard;
        if let Some(slot) = state.entries.get_mut(key) {
            let old_tick = slot.last_used;
            state.tick = state.tick.saturating_add(1);
            let new_tick = state.tick;
            slot.last_used = new_tick;
            let value = Arc::clone(&slot.value);
            state.lru_order.remove(&old_tick);
            state.lru_order.insert(new_tick, *key);
            state.hits = state.hits.saturating_add(1);
            return Some(value);
        }
        state.misses = state.misses.saturating_add(1);
        None
    }

    pub(super) fn insert(&self, key: StrokeDabCacheKey, value: Arc<CachedStrokeDabs>) -> Arc<CachedStrokeDabs> {
        let bytes = value.approx_bytes();
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *guard;
        if state.max_entries == 0 || bytes > state.max_bytes {
            return value;
        }
        if let Some(slot) = state.entries.get_mut(&key) {
            let old_tick = slot.last_used;
            state.tick = state.tick.saturating_add(1);
            let new_tick = state.tick;
            slot.last_used = new_tick;
            let existing = Arc::clone(&slot.value);
            state.lru_order.remove(&old_tick);
            state.lru_order.insert(new_tick, key);
            return existing;
        }
        loop {
            if state.entries.len() < state.max_entries && state.used_bytes.saturating_add(bytes) <= state.max_bytes {
                break;
            }
            let Some((_, victim_key)) = state.lru_order.pop_first() else {
                break;
            };
            if let Some(victim) = state.entries.remove(&victim_key) {
                state.used_bytes = state.used_bytes.saturating_sub(victim.bytes);
                state.evictions = state.evictions.saturating_add(1);
            }
        }
        if state.entries.len() < state.max_entries && state.used_bytes.saturating_add(bytes) <= state.max_bytes {
            state.tick = state.tick.saturating_add(1);
            let new_tick = state.tick;
            state.lru_order.insert(new_tick, key);
            state.entries.insert(key, CacheSlot { value: Arc::clone(&value), bytes, last_used: new_tick });
            state.used_bytes = state.used_bytes.saturating_add(bytes);
            state.inserts = state.inserts.saturating_add(1);
        }
        value
    }

    pub(super) fn record_bypassed_small(&self) {
        self.bypassed_small.fetch_add(1, Ordering::Relaxed);
    }
}

/// Process-wide bounded cross-tile stroke dab LRU cache used by default in world-brush rasterization.
pub fn global_stroke_dab_cache() -> &'static StrokeDabCache {
    static GLOBAL: OnceLock<StrokeDabCache> = OnceLock::new();
    GLOBAL.get_or_init(StrokeDabCache::new)
}

/// Clear all entries from the global cross-tile stroke dab cache (e.g. on scope purge / canvas switch).
pub fn clear_stroke_dab_cache() {
    global_stroke_dab_cache().clear();
}

/// Inspect current memory usage and hit/miss/eviction statistics of the global stroke dab cache.
pub fn stroke_dab_cache_stats() -> StrokeDabCacheStats {
    global_stroke_dab_cache().stats()
}

/// Result of resolving canonical dabs for one stroke rasterization.
pub(super) enum ResolvedStrokeDabs {
    Cached(Arc<CachedStrokeDabs>),
    Direct { dabs: Vec<Dab>, duals: Vec<Dab> },
}

#[inline]
pub(super) fn should_cache_stroke(point_count: usize, dab_count: usize) -> bool {
    point_count >= STROKE_DAB_CACHE_MIN_POINTS || dab_count >= STROKE_DAB_CACHE_MIN_DABS
}

/// Test whether two `[min_x, min_y, max_x, max_y]` brush-space AABBs intersect.
///
/// Finite inverted sentinel boxes (`min > max`) never intersect. Non-finite coordinates
/// (`NaN`/`inf` from degenerate edge cases) fail safe by returning `true` so dabs are never dropped.
#[inline]
pub(super) fn rects_intersect(a: [f64; 4], b: [f64; 4]) -> bool {
    if a[0] > a[2] || a[1] > a[3] || b[0] > b[2] || b[1] > b[3] {
        return false;
    }
    if !a.iter().chain(b.iter()).all(|v| v.is_finite()) {
        return true;
    }
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

fn union_aabb(acc: Option<[f64; 4]>, next: [f64; 4]) -> Option<[f64; 4]> {
    match acc {
        Some(a) => Some([a[0].min(next[0]), a[1].min(next[1]), a[2].max(next[2]), a[3].max(next[3])]),
        None => Some(next),
    }
}

fn tip_max_dim(tip: &BrushTip) -> Option<f64> {
    match tip {
        BrushTip::Round => None,
        BrushTip::Procedural { size, .. } => Some(f64::from((*size).clamp(8, 256))),
        BrushTip::Sampled { width, height, .. } => Some(f64::from((*width).max(*height).max(1))),
    }
}

/// Strict zoom-independent upper bound on `ScaledTipProfile::new(radius, hardness, phys_per_brush).reach.max(radius)`
/// across all `phys_per_brush > 0.0`.
fn max_round_reach(radius: f32, hardness: f32) -> f64 {
    let h = if hardness.is_nan() { 0.0 } else { hardness.clamp(0.0, 1.0) } * 10.0;
    let i = (h.floor() as usize).min(9);
    let t = h - i as f32;
    let a = TIP_SHAPE.get(i).copied().unwrap_or((0.0, 0.664));
    let b = TIP_SHAPE.get(i + 1).copied().unwrap_or((1.0, 0.0));
    let r0 = f64::from(a.0 + (b.0 - a.0) * t);
    let s = f64::from(a.1 + (b.1 - a.1) * t);
    let r = f64::from(radius.max(0.0));
    let edge_max = f64::from(TIP_EDGE_PX).min(0.3 * r).max(0.25);
    let shoulder_max = (s * r).max(edge_max).max(1e-4);
    (r0 * r + 2.6 * shoulder_max).max(r)
}

/// Conservative zoom-independent brush-space AABB for one generated dab.
///
/// Excludes only the per-query pixel margin (`brush_per_phys`), which is applied to
/// `tile_brush_rect`. Guaranteed to strictly enclose the brush-space footprint tested by
/// `StrokeRenderCtx::prepare_dab` at every zoom / LOD level.
pub(super) fn dab_brush_aabb(brush: &StrokeBrush, d: &Dab, dual: bool) -> Option<[f64; 4]> {
    if !d.center.x.is_finite() || !d.center.y.is_finite() || !d.radius.is_finite() || d.radius <= 0.0 || !d.angle.is_finite() || !d.roundness.is_finite() {
        return None;
    }
    let aliased = brush.aliased && !dual;
    let (cx, cy) = if aliased {
        let (gx, gy) = grid_center(d.center.x, d.center.y, 2.0 * d.radius);
        (f64::from(gx), f64::from(gy))
    } else {
        (d.center.x, d.center.y)
    };
    if !cx.is_finite() || !cy.is_finite() {
        return Some([f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY]);
    }
    let tip_dim = if dual { brush.dual_brush.as_deref().and_then(|db| tip_max_dim(&db.tip)) } else { tip_max_dim(&brush.tip) };
    let r = f64::from(d.radius);
    let reach = if let Some(big) = tip_dim {
        // Bounds both `use_sampled_affine` (`u, v` padded by 1 texel + quantized `q_r <= 1.001*r`
        // + `1e-3` margin, rotated by `|cs| + |sn| <= SQRT_2`) and fallback `r * SQRT_2`.
        std::f64::consts::SQRT_2 * ((1.0 + 2.0 / big) * (r * 1.001) + 2e-3)
    } else if aliased && brush.square {
        r * std::f64::consts::SQRT_2
    } else if aliased {
        r
    } else {
        let hardness = if dual { brush.dual_brush.as_deref().map_or(1.0, |db| db.hardness) } else { brush.hardness };
        max_round_reach(d.radius, hardness)
    };
    let pad = reach + 1e-2;
    let min_x = cx - pad;
    let min_y = cy - pad;
    let max_x = cx + pad;
    let max_y = cy + pad;
    if !min_x.is_finite() || !min_y.is_finite() || !max_x.is_finite() || !max_y.is_finite() {
        return Some([f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::INFINITY]);
    }
    Some([min_x, min_y, max_x, max_y])
}

/// Build [`CachedStrokeDabs`] with tight padded `dabs_aabb`, `chunk_aabbs`, and `dual_chunk_aabbs`.
pub(super) fn build_cached_stroke_dabs(brush: &StrokeBrush, mut dabs: Vec<Dab>, mut duals: Vec<Dab>) -> CachedStrokeDabs {
    dabs.shrink_to_fit();
    duals.shrink_to_fit();
    let mut overall: Option<[f64; 4]> = None;
    let mut chunk_aabbs = Vec::with_capacity(dabs.len().div_ceil(DAB_CHUNK));
    for chunk in dabs.chunks(DAB_CHUNK) {
        let mut cbox: Option<[f64; 4]> = None;
        for d in chunk {
            if let Some(bb) = dab_brush_aabb(brush, d, false) {
                cbox = union_aabb(cbox, bb);
            }
        }
        if let Some(bb) = cbox {
            overall = union_aabb(overall, bb);
            chunk_aabbs.push(bb);
        } else {
            chunk_aabbs.push(EMPTY_AABB);
        }
    }
    let mut dual_chunk_aabbs = Vec::with_capacity(duals.len().div_ceil(DAB_CHUNK));
    for chunk in duals.chunks(DAB_CHUNK) {
        let mut cbox: Option<[f64; 4]> = None;
        for d in chunk {
            if let Some(bb) = dab_brush_aabb(brush, d, true) {
                cbox = union_aabb(cbox, bb);
            }
        }
        if let Some(bb) = cbox {
            overall = union_aabb(overall, bb);
            dual_chunk_aabbs.push(bb);
        } else {
            dual_chunk_aabbs.push(EMPTY_AABB);
        }
    }
    chunk_aabbs.shrink_to_fit();
    dual_chunk_aabbs.shrink_to_fit();
    let dabs_aabb = overall.unwrap_or(EMPTY_AABB);
    CachedStrokeDabs { dabs, duals, dabs_aabb, chunk_aabbs, dual_chunk_aabbs }
}

fn hash_dynamic(h: &mut blake3::Hasher, d: &BrushDynamic) {
    h.update(&d.jitter.to_bits().to_le_bytes());
    h.update(&[d.control as u8]);
    h.update(&d.fade_steps.to_le_bytes());
    h.update(&d.minimum.to_bits().to_le_bytes());
    match &d.curve {
        None => {
            h.update(&[0]);
        }
        Some(pts) => {
            h.update(&[1]);
            h.update(&(pts.len() as u64).to_le_bytes());
            for p in pts {
                h.update(&p[0].to_bits().to_le_bytes());
                h.update(&p[1].to_bits().to_le_bytes());
            }
        }
    }
}

fn hash_tip_geom(h: &mut blake3::Hasher, tip: &BrushTip) {
    match tip {
        BrushTip::Round => {
            h.update(&[0]);
        }
        BrushTip::Procedural { size, .. } => {
            h.update(&[1]);
            h.update(&(*size).clamp(8, 256).to_le_bytes());
        }
        BrushTip::Sampled { width, height, .. } => {
            h.update(&[2]);
            h.update(&width.to_le_bytes());
            h.update(&height.to_le_bytes());
        }
    }
}

/// Compute the `(StrokeId, blake3_content_sig: [u8; 16])` key covering every stroke & brush
/// parameter that affects `DabGenerator` output or zoom-independent dab AABBs.
pub(super) fn stroke_dab_cache_key(stroke: &Stroke, brush: &StrokeBrush) -> StrokeDabCacheKey {
    let mut h = blake3::Hasher::new();
    h.update(b"KSDB01\0");

    // Stroke geometry & per-point samples.
    h.update(&stroke.width.to_bits().to_le_bytes());
    h.update(&stroke.color.rgba[0].to_bits().to_le_bytes());
    h.update(&stroke.color.rgba[1].to_bits().to_le_bytes());
    h.update(&stroke.color.rgba[2].to_bits().to_le_bytes());
    h.update(&[u8::from(stroke.erase)]);
    h.update(&(stroke.points.len() as u64).to_le_bytes());
    for p in &stroke.points {
        h.update(&p[0].to_bits().to_le_bytes());
        h.update(&p[1].to_bits().to_le_bytes());
    }
    match &stroke.samples {
        None => {
            h.update(&[0]);
        }
        Some(samples) => {
            h.update(&[1]);
            h.update(&(samples.len() as u64).to_le_bytes());
            for s in samples {
                h.update(&s.time_ms.to_bits().to_le_bytes());
                h.update(&s.pressure.to_bits().to_le_bytes());
                h.update(&s.tilt_x.to_bits().to_le_bytes());
                h.update(&s.tilt_y.to_bits().to_le_bytes());
                h.update(&s.rotation.to_bits().to_le_bytes());
                h.update(&s.wheel.to_bits().to_le_bytes());
            }
        }
    }

    // Core brush parameters affecting dab generation or AABB reach.
    h.update(&brush.authored_size.to_bits().to_le_bytes());
    h.update(&brush.hardness.to_bits().to_le_bytes());
    h.update(&brush.spacing.to_bits().to_le_bytes());
    h.update(&[u8::from(brush.spacing_enabled)]);
    h.update(&brush.opacity.to_bits().to_le_bytes());
    h.update(&brush.flow.to_bits().to_le_bytes());
    h.update(&[u8::from(brush.pressure_size), u8::from(brush.pressure_opacity)]);
    for ch in brush.background {
        h.update(&ch.to_bits().to_le_bytes());
    }
    h.update(&[u8::from(brush.behind), brush.mode as u8]);
    hash_tip_geom(&mut h, &brush.tip);
    h.update(&brush.angle.to_bits().to_le_bytes());
    h.update(&brush.roundness.to_bits().to_le_bytes());
    h.update(&[
        u8::from(brush.flip_x),
        u8::from(brush.flip_y),
        u8::from(brush.aliased),
        u8::from(brush.square),
        u8::from(brush.noise),
        u8::from(brush.wet_edges),
        u8::from(brush.build_up),
    ]);
    h.update(&brush.build_up_rate.to_bits().to_le_bytes());
    h.update(&brush.seed.to_le_bytes());

    match &brush.shape_dynamics {
        None => {
            h.update(&[0]);
        }
        Some(sd) => {
            h.update(&[1]);
            hash_dynamic(&mut h, &sd.size);
            h.update(&sd.tilt_scale.to_bits().to_le_bytes());
            hash_dynamic(&mut h, &sd.angle);
            hash_dynamic(&mut h, &sd.roundness);
            h.update(&[u8::from(sd.flip_x_jitter), u8::from(sd.flip_y_jitter), u8::from(sd.brush_projection)]);
        }
    }
    match &brush.scattering {
        None => {
            h.update(&[0]);
        }
        Some(sc) => {
            h.update(&[1]);
            hash_dynamic(&mut h, &sc.scatter);
            h.update(&[u8::from(sc.both_axes)]);
            h.update(&sc.count.to_le_bytes());
            hash_dynamic(&mut h, &sc.count_jitter);
        }
    }
    match &brush.texture {
        None => {
            h.update(&[0]);
        }
        Some(tx) => {
            h.update(&[1, u8::from(tx.each_tip)]);
            h.update(&tx.depth.to_bits().to_le_bytes());
            hash_dynamic(&mut h, &tx.depth_jitter);
        }
    }
    match &brush.dual_brush {
        None => {
            h.update(&[0]);
        }
        Some(db) => {
            h.update(&[1, db.mode as u8]);
            hash_tip_geom(&mut h, &db.tip);
            h.update(&db.size.to_bits().to_le_bytes());
            h.update(&db.hardness.to_bits().to_le_bytes());
            h.update(&db.roundness.to_bits().to_le_bytes());
            h.update(&db.angle.to_bits().to_le_bytes());
            h.update(&db.spacing.to_bits().to_le_bytes());
            h.update(&db.scatter.to_bits().to_le_bytes());
            h.update(&[u8::from(db.both_axes)]);
            h.update(&db.count.to_le_bytes());
            h.update(&[u8::from(db.flip)]);
        }
    }
    match &brush.color_dynamics {
        None => {
            h.update(&[0]);
        }
        Some(cd) => {
            h.update(&[1, u8::from(cd.per_tip)]);
            hash_dynamic(&mut h, &cd.fg_bg);
            h.update(&cd.hue_jitter.to_bits().to_le_bytes());
            h.update(&cd.saturation_jitter.to_bits().to_le_bytes());
            h.update(&cd.brightness_jitter.to_bits().to_le_bytes());
            h.update(&cd.purity.to_bits().to_le_bytes());
        }
    }
    match &brush.transfer {
        None => {
            h.update(&[0]);
        }
        Some(tr) => {
            h.update(&[1]);
            hash_dynamic(&mut h, &tr.opacity);
            hash_dynamic(&mut h, &tr.flow);
        }
    }
    match &brush.pose {
        None => {
            h.update(&[0]);
        }
        Some(po) => {
            h.update(&[1]);
            h.update(&po.tilt_x.to_bits().to_le_bytes());
            h.update(&po.tilt_y.to_bits().to_le_bytes());
            h.update(&po.rotation.to_bits().to_le_bytes());
            h.update(&po.pressure.to_bits().to_le_bytes());
            h.update(&[u8::from(po.override_tilt_x), u8::from(po.override_tilt_y), u8::from(po.override_rotation), u8::from(po.override_pressure)]);
        }
    }
    match &brush.smoothing {
        None => {
            h.update(&[0]);
        }
        Some(sm) => {
            h.update(&[1]);
            h.update(&sm.amount.to_bits().to_le_bytes());
            h.update(&[u8::from(sm.pulled_string), u8::from(sm.catch_up), u8::from(sm.catch_up_on_end), u8::from(sm.adjust_for_zoom)]);
            h.update(&sm.zoom.to_bits().to_le_bytes());
        }
    }

    let hash = h.finalize();
    let mut sig = [0u8; 16];
    if let Some(prefix) = hash.as_bytes().get(..16) {
        sig.copy_from_slice(prefix);
    }
    (stroke.id, sig)
}

/// Resolve canonical brush-space dabs via `cache` (if `Some`) or directly (if `None`).
///
/// Runs `DabGenerator` outside the cache mutex and aborts without inserting if `cancel`
/// fires at any point during generation.
pub(super) fn resolve_stroke_dabs(
    stroke: &Stroke,
    brush: &StrokeBrush,
    cache: Option<&StrokeDabCache>,
    cancel: Option<&AtomicBool>,
) -> Option<ResolvedStrokeDabs> {
    resolve_stroke_dabs_with_hook(stroke, brush, cache, cancel, |_| {})
}

pub(super) fn resolve_stroke_dabs_with_hook(
    stroke: &Stroke,
    brush: &StrokeBrush,
    cache: Option<&StrokeDabCache>,
    cancel: Option<&AtomicBool>,
    on_chunk: impl FnMut(usize),
) -> Option<ResolvedStrokeDabs> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    let Some(cache) = cache else {
        let settings = to_generator_settings(stroke, brush);
        let smoothing_zoom = brush.smoothing.as_ref().map_or(1.0, |sm| sm.zoom);
        let mut generator = DabGenerator::new(&settings, smoothing_zoom);
        let points = stroke_points_in_brush_space(stroke, brush);
        let (dabs, duals) = generate_capped_dabs_with_hook(&mut generator, &points, cancel, on_chunk)?;
        return Some(ResolvedStrokeDabs::Direct { dabs, duals });
    };

    let key = stroke_dab_cache_key(stroke, brush);
    if let Some(cached) = cache.get(&key) {
        return Some(ResolvedStrokeDabs::Cached(cached));
    }

    let settings = to_generator_settings(stroke, brush);
    let smoothing_zoom = brush.smoothing.as_ref().map_or(1.0, |sm| sm.zoom);
    let mut generator = DabGenerator::new(&settings, smoothing_zoom);
    let points = stroke_points_in_brush_space(stroke, brush);
    let (dabs, duals) = generate_capped_dabs_with_hook(&mut generator, &points, cancel, on_chunk)?;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    if should_cache_stroke(points.len(), dabs.len()) {
        let built = Arc::new(build_cached_stroke_dabs(brush, dabs, duals));
        let stored = cache.insert(key, built);
        Some(ResolvedStrokeDabs::Cached(stored))
    } else {
        cache.record_bypassed_small();
        Some(ResolvedStrokeDabs::Direct { dabs, duals })
    }
}
