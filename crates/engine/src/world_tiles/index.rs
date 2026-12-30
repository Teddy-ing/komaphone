//! Octave-bucketed world spatial index and bounded sparse `8×8` per-layer micro-summary tree.
//!
//! Eliminates the legacy `MAX_VISIBLE_STROKES = 4,096` depth-0 overview ceiling and
//! supports O(log N) copy-on-write per-layer incremental event apply/undo (powering live
//! edits and catch-up playback without cloning untouched layers or 15k-entry maps) while
//! preserving exact per-layer chronological shared-paper ordering across all 8 layers
//! between direct objects (strokes, media, raster patches) and sub-pixel deep summaries.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use photocraft_scene::shared::{
    AcceptedOp, Applied, CowMap, DeviceId, Edit, MAX_EVENT_PAGE, MediaId, PatchId, PatchKind, SharedMedia, SharedPatch, SharedStroke, WorldLayer, WorldState,
};
use photocraft_scene::spatial::{TILE_LOGICAL, TileKey, WorldRect, media_world_rect, patch_world_rect, pixel_ticks, stroke_world_rect};
use photocraft_scene::{LAYER_COUNT, Stroke, StrokeId, coordinates};

use super::{LayerTileKey, SceneDirtyDelta};
use crate::{EngineError, Result};

/// Maximum sparse summary level (`cell_span(32) = 1 << 99`, covering up to depth-0 overview).
pub const MAX_SUMMARY_LEVEL: u8 = 32;
/// Hard bound on summary nodes visited per tile during cold overview rendering.
pub const MAX_SUMMARY_NODES_PER_TILE: usize = 512;
/// Maximum interleaved sub-pixel objects expanded when a coarse direct stroke
/// from any device straddles a summary epoch on the same layer.
pub const MAX_INTERLEAVED_EXPAND: usize = 256;
/// Maximum combined diverged tail events (`old_tail + new_tail`) walked by
/// [`WorldSceneIndex::reconcile_diverged`] before returning `Ok(None)` for full rebuild.
pub const MAX_DIVERGED_EVENT_WALK: u64 = 1024;
/// Maximum segment count per overlapping polyline sub-AABB chunk for long unsmoothed strokes.
pub const POLYLINE_CHUNK_PTS: usize = 32;
/// Number of tracked extent octaves (`0..=119`).
const EXTENT_BIT_COUNT: usize = 120;

pub(crate) struct ReconcilePlan {
    remove_objects: Vec<SceneObject>,
    insert_entries: Vec<IndexedEntry>,
}

fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

fn validate_layer(layer: u8) -> Result<u8> {
    if usize::from(layer) >= LAYER_COUNT {
        return Err(err("Scene object layer out of bounds"));
    }
    Ok(layer)
}

/// Returns `true` iff stroke smoothing is active (`smoothing.amount > 0.0`, or non-finite).
/// Matches `photocraft_paint::dynamics::Smoother::active()` where legacy `brush: None`,
/// `smoothing: None`, and `smoothing.amount <= 0.0` are identity (unsmoothed).
#[inline]
fn has_active_smoothing(stroke: &Stroke) -> bool {
    stroke.brush.as_deref().and_then(|b| b.smoothing.as_ref()).is_some_and(|sm| !sm.amount.is_finite() || sm.amount > 0.0)
}

/// Exact conservative radial reach in world ticks matching [`stroke_world_rect`].
fn stroke_radius_ticks(stroke: &Stroke) -> Result<i128> {
    let reach = stroke.brush.as_ref().map_or(1.0, |b| b.reach_factor().max(1.0));
    let unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
    let radius_f = (unit as f64) * (stroke.width * 0.5 * reach * 1.15);
    Ok(if radius_f.is_finite() && radius_f > 0.0 { (radius_f.ceil() as i128).saturating_add(unit / 4 + 2) } else { unit })
}

/// Compute both the global conservative AABB and (when `stroke.points.len() > POLYLINE_CHUNK_PTS`
/// and `!has_active_smoothing(stroke)`) contiguous overlapping chunk sub-AABBs
/// `[i..=(i + POLYLINE_CHUNK_PTS).min(len - 1)]` expanded by the exact same radius ticks.
fn build_stroke_rect_and_chunks(stroke: &Stroke) -> Result<(WorldRect, Option<Arc<[WorldRect]>>)> {
    let len = stroke.points.len();
    if len <= POLYLINE_CHUNK_PTS || has_active_smoothing(stroke) {
        let rect = stroke_world_rect(stroke).map_err(|e| err(e.to_string()))?;
        return Ok((rect, None));
    }
    let first = stroke.points.first().ok_or_else(|| err("stroke has no points"))?;
    let radius = stroke_radius_ticks(stroke)?;
    let limit = coordinates::extent().map_err(|e| err(e.to_string()))?;
    let max_coord = limit - 1;
    let mut prev_wp = coordinates::point(&stroke.anchor, *first).map_err(|e| err(e.to_string()))?;
    let mut g_min_x = prev_wp.x.0;
    let mut g_min_y = prev_wp.y.0;
    let mut g_max_x = prev_wp.x.0;
    let mut g_max_y = prev_wp.y.0;
    let chunk_count = (len - 1).div_ceil(POLYLINE_CHUNK_PTS);
    let mut chunks = Vec::with_capacity(chunk_count);
    let mut i = 0usize;
    while i + 1 < len {
        let end = (i + POLYLINE_CHUNK_PTS).min(len - 1);
        let mut c_min_x = prev_wp.x.0;
        let mut c_min_y = prev_wp.y.0;
        let mut c_max_x = prev_wp.x.0;
        let mut c_max_y = prev_wp.y.0;
        for p in stroke.points.get((i + 1)..=end).unwrap_or_default() {
            let wp = coordinates::point(&stroke.anchor, *p).map_err(|e| err(e.to_string()))?;
            c_min_x = c_min_x.min(wp.x.0);
            c_min_y = c_min_y.min(wp.y.0);
            c_max_x = c_max_x.max(wp.x.0);
            c_max_y = c_max_y.max(wp.y.0);
            prev_wp = wp;
        }
        g_min_x = g_min_x.min(c_min_x);
        g_min_y = g_min_y.min(c_min_y);
        g_max_x = g_max_x.max(c_max_x);
        g_max_y = g_max_y.max(c_max_y);
        chunks.push(WorldRect {
            min_x: c_min_x.saturating_sub(radius).max(-limit),
            min_y: c_min_y.saturating_sub(radius).max(-limit),
            max_x: c_max_x.saturating_add(radius).min(max_coord),
            max_y: c_max_y.saturating_add(radius).min(max_coord),
        });
        i = end;
    }
    let rect = WorldRect {
        min_x: g_min_x.saturating_sub(radius).max(-limit),
        min_y: g_min_y.saturating_sub(radius).max(-limit),
        max_x: g_max_x.saturating_add(radius).min(max_coord),
        max_y: g_max_y.saturating_add(radius).min(max_coord),
    };
    Ok((rect, Some(Arc::from(chunks))))
}

#[inline]
fn chunks_intersect(chunks: Option<&[WorldRect]>, query_rect: &WorldRect) -> bool {
    match chunks {
        Some(list) => list.iter().any(|c| c.intersects(query_rect)),
        None => true,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SceneObject {
    Stroke(StrokeId),
    Media(MediaId),
    Patch(PatchId),
}

#[derive(Clone, Debug)]
pub struct IndexedEntry {
    pub object: SceneObject,
    pub layer: u8,
    pub rect: WorldRect,
    pub device: DeviceId,
    pub created_rev: u64,
    pub changed_rev: u64,
    /// `floor(log2(rect.max_extent_ticks()))`, clamped to `0..=119`.
    pub extent_bit: u8,
    /// `extent_bit / 3`, clamped to `0..=MAX_SUMMARY_LEVEL`.
    pub leaf_level: u8,
    pub visible: bool,
    /// Exact conservative overlapping polyline chunk sub-AABBs populated ONLY when
    /// `stroke.points.len() > 32` and `!has_active_smoothing(stroke)`. Always `None`
    /// for smoothed strokes (`smoothing.amount > 0.0`), short strokes, media, and patches.
    pub polyline_chunks: Option<Arc<[WorldRect]>>,
}

/// Deterministic chronological ordering key within a shared-canvas layer:
/// `(created_rev, kind_rank, device, object_id)`.
/// `kind_rank`: `0 = Summary`, `1 = Media`, `2 = Stroke`, `3 = Patch`, `4 = LivePreview`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChronologicalKey {
    pub created_rev: u64,
    pub kind_rank: u8,
    pub device: Option<DeviceId>,
    pub object_id: [u8; 16],
}

fn hex16(s: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let b = s.as_bytes();
    let nibble = |c: u8| -> u8 {
        match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => 0,
        }
    };
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = b.get(i * 2).copied().map_or(0, nibble);
        let lo = b.get(i * 2 + 1).copied().map_or(0, nibble);
        *slot = (hi << 4) | lo;
    }
    out
}

fn summary_id(key: SummaryKey) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    h.update(&[key.level]);
    h.update(&key.cx.to_le_bytes());
    h.update(&key.cy.to_le_bytes());
    let bytes = h.finalize();
    let mut out = [0u8; 16];
    if let Some(src) = bytes.as_bytes().get(..16) {
        out.copy_from_slice(src);
    }
    out
}

impl ChronologicalKey {
    pub fn summary(min_rev: u64, key: SummaryKey) -> Self {
        Self { created_rev: min_rev, kind_rank: 0, device: None, object_id: summary_id(key) }
    }

    pub fn media(created_rev: u64, device: DeviceId, id: MediaId) -> Self {
        Self { created_rev, kind_rank: 1, device: Some(device), object_id: hex16(id.as_str()) }
    }

    pub fn stroke(created_rev: u64, device: DeviceId, id: StrokeId) -> Self {
        Self { created_rev, kind_rank: 2, device: Some(device), object_id: hex16(id.as_str()) }
    }

    pub fn patch(created_rev: u64, device: DeviceId, id: PatchId) -> Self {
        Self { created_rev, kind_rank: 3, device: Some(device), object_id: hex16(id.as_str()) }
    }

    pub fn preview(created_rev: u64, device: DeviceId, id: StrokeId) -> Self {
        Self { created_rev, kind_rank: 4, device: Some(device), object_id: hex16(id.as_str()) }
    }

    pub fn entry(entry: &IndexedEntry) -> Self {
        match entry.object {
            SceneObject::Media(id) => Self::media(entry.created_rev, entry.device, id),
            SceneObject::Stroke(id) => Self::stroke(entry.created_rev, entry.device, id),
            SceneObject::Patch(id) => Self::patch(entry.created_rev, entry.device, id),
        }
    }
}

/// Sparse `8×8` premultiplied RGBA `[f32; 4]` micro-summary for objects on one layer
/// over a contiguous revision interval `[min_rev, max_rev]`.
#[derive(Clone, Debug)]
pub struct SummaryEpoch {
    pub layer: u8,
    pub min_rev: u64,
    pub max_rev: u64,
    pub object_count: u32,
    /// Sorted `(subcell_idx 0..64, premultiplied [r, g, b, a])` for populated sub-cells only.
    pub cells: Vec<(u8, [f32; 4])>,
}

impl SummaryEpoch {
    fn average_pixel(&self) -> [f32; 4] {
        let mut sum = [0.0f32; 4];
        for &(_, px) in &self.cells {
            sum[0] += px[0];
            sum[1] += px[1];
            sum[2] += px[2];
            sum[3] += px[3];
        }
        [sum[0] / 64.0, sum[1] / 64.0, sum[2] / 64.0, sum[3] / 64.0]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SummaryKey {
    pub level: u8,
    pub cx: i128,
    pub cy: i128,
}

impl SummaryKey {
    #[inline]
    pub fn cell_span(level: u8) -> i128 {
        1_i128 << (u32::from(level.min(MAX_SUMMARY_LEVEL)) * 3 + 3)
    }

    #[inline]
    pub fn subcell_span(level: u8) -> i128 {
        1_i128 << (u32::from(level.min(MAX_SUMMARY_LEVEL)) * 3)
    }

    pub fn world_rect(self) -> WorldRect {
        let span = Self::cell_span(self.level);
        let min_x = self.cx.saturating_mul(span);
        let min_y = self.cy.saturating_mul(span);
        WorldRect { min_x, min_y, max_x: min_x.saturating_add(span), max_y: min_y.saturating_add(span) }
    }

    pub fn subcell_rect(self, sub_idx: u8) -> WorldRect {
        let sub = Self::subcell_span(self.level);
        let base = self.world_rect();
        let sx = i128::from(sub_idx & 7);
        let sy = i128::from((sub_idx >> 3) & 7);
        let min_x = base.min_x.saturating_add(sx.saturating_mul(sub));
        let min_y = base.min_y.saturating_add(sy.saturating_mul(sub));
        WorldRect { min_x, min_y, max_x: min_x.saturating_add(sub), max_y: min_y.saturating_add(sub) }
    }

    pub fn parent(self) -> Option<(Self, u8)> {
        if self.level >= MAX_SUMMARY_LEVEL {
            return None;
        }
        let px = self.cx.div_euclid(8);
        let py = self.cy.div_euclid(8);
        let sx = self.cx.rem_euclid(8) as u8;
        let sy = self.cy.rem_euclid(8) as u8;
        Some((Self { level: self.level + 1, cx: px, cy: py }, sy * 8 + sx))
    }

    pub fn child(self, sub_idx: u8) -> Option<Self> {
        if self.level == 0 {
            return None;
        }
        let sx = i128::from(sub_idx & 7);
        let sy = i128::from((sub_idx >> 3) & 7);
        Some(Self { level: self.level - 1, cx: self.cx.checked_mul(8)?.checked_add(sx)?, cy: self.cy.checked_mul(8)?.checked_add(sy)? })
    }
}

#[derive(Clone, Default)]
struct LayerSummarySlot {
    /// Visible objects on this layer whose `leaf_level == this node's level`.
    /// Stored in a COW map so cloning a densely populated slot stays O(1).
    leaves: CowMap<SceneObject, ()>,
    /// Bit `sy * 8 + sx` is set iff child `(level - 1, cx*8+sx, cy*8+sy)` has a non-empty slot for this layer.
    child_mask: u64,
    /// Cached `8×8` summary of ONLY the strictly deeper subtree (`level - 1` children) on this layer.
    children_summary: Option<SummaryEpoch>,
    /// Cached 1-pixel total average of `children_summary` + `leaves` on this layer,
    /// fed upward into `parent.children_summary`.
    total_pixel: Option<(u64, u64, u32, [f32; 4])>,
}

/// Resolved direct objects and sub-pixel per-layer summary items intersecting one world tile.
pub struct TileQuery {
    pub direct: Vec<SceneObject>,
    pub summaries: Vec<(SummaryKey, SummaryEpoch)>,
    pub summary_nodes_visited: usize,
}

/// Resolved direct objects and sub-pixel micro-summaries intersecting one `(tile, layer)`.
pub struct LayerTileQuery {
    pub layer: u8,
    pub direct: Vec<SceneObject>,
    pub summaries: Vec<(SummaryKey, SummaryEpoch)>,
    pub summary_nodes_visited: usize,
}

impl LayerTileQuery {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.direct.is_empty() && self.summaries.is_empty()
    }
}

#[inline]
fn floor_log2_u128(v: u128) -> u8 {
    let bit = 127u32.saturating_sub(v.max(1).leading_zeros());
    bit.min(119) as u8
}

#[inline]
fn direct_bucket_span(extent_bit: u8) -> i128 {
    // Span is 4× the object's extent octave (still bounding each object to 1..=4 cells while
    // keeping dense-mural buckets ~16× tighter than 16×). For the clamped top octave (`119`),
    // retain `1 << 125` so ultra-huge objects never fan out across many cells.
    let shift = if extent_bit >= 119 { 125 } else { (u32::from(extent_bit) + 2).min(125) };
    1_i128 << shift
}

#[inline]
fn rect_touches_boundary(rect: &WorldRect, bounds: &WorldRect) -> bool {
    rect.min_x <= bounds.min_x || rect.max_x >= bounds.max_x || rect.min_y <= bounds.min_y || rect.max_y >= bounds.max_y
}

/// Per-layer direct spatial grid cell storing Structure-of-Arrays `(rects, objects, chunks)` inline
/// plus an exact union bounding box for O(1) out-of-bounds rejection without `entries` lookups.
#[derive(Clone)]
struct DirectBucket {
    bounds: WorldRect,
    rects: Vec<WorldRect>,
    objects: Vec<SceneObject>,
    /// Optional polyline sub-AABB chunks aligned 1:1 with `rects` and `objects`.
    chunks: Vec<Option<Arc<[WorldRect]>>>,
}

impl DirectBucket {
    fn new(obj: SceneObject, rect: WorldRect, polyline_chunks: Option<Arc<[WorldRect]>>) -> Self {
        Self { bounds: rect, rects: vec![rect], objects: vec![obj], chunks: vec![polyline_chunks] }
    }

    fn push(&mut self, obj: SceneObject, rect: WorldRect, polyline_chunks: Option<Arc<[WorldRect]>>) {
        self.bounds = self.bounds.union(&rect);
        self.rects.push(rect);
        self.objects.push(obj);
        self.chunks.push(polyline_chunks);
    }

    fn remove(&mut self, obj: SceneObject) -> Option<WorldRect> {
        let pos = self.objects.iter().position(|o| *o == obj)?;
        self.objects.swap_remove(pos);
        let removed_rect = (pos < self.rects.len()).then(|| self.rects.swap_remove(pos))?;
        if pos < self.chunks.len() {
            self.chunks.swap_remove(pos);
        }
        if !self.rects.is_empty() && rect_touches_boundary(&removed_rect, &self.bounds) {
            let mut iter = self.rects.iter();
            if let Some(&first) = iter.next() {
                self.bounds = iter.fold(first, |acc, r| acc.union(r));
            }
        }
        Some(removed_rect)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    fn any_intersects(&self, query_rect: &WorldRect) -> bool {
        for (i, r) in self.rects.iter().enumerate() {
            if r.intersects(query_rect) && chunks_intersect(self.chunks.get(i).and_then(Option::as_deref), query_rect) {
                return true;
            }
        }
        false
    }

    fn collect_intersecting(&self, query_rect: &WorldRect, seen: &mut BTreeSet<SceneObject>, out: &mut Vec<SceneObject>) {
        for (i, (r, &obj)) in self.rects.iter().zip(self.objects.iter()).enumerate() {
            if r.intersects(query_rect) && chunks_intersect(self.chunks.get(i).and_then(Option::as_deref), query_rect) && seen.insert(obj) {
                out.push(obj);
            }
        }
    }
}

#[inline]
fn direct_cell_range(rect: WorldRect, extent_bit: u8) -> (i128, i128, i128, i128) {
    let span = direct_bucket_span(extent_bit);
    (rect.min_x.div_euclid(span), rect.max_x.div_euclid(span), rect.min_y.div_euclid(span), rect.max_y.div_euclid(span))
}

#[inline]
fn summary_cell_for_rect(rect: WorldRect, level: u8) -> SummaryKey {
    let span = SummaryKey::cell_span(level);
    let mid_x = rect.min_x + (rect.max_x - rect.min_x) / 2;
    let mid_y = rect.min_y + (rect.max_y - rect.min_y) / 2;
    SummaryKey { level, cx: mid_x.div_euclid(span), cy: mid_y.div_euclid(span) }
}

/// Strictly isolated per-layer spatial state shared via `Arc` across [`WorldSceneIndex`] snapshots.
///
/// Mutating an object on Layer `K` calls `Arc::make_mut` ONLY on `layers[K]` (leaving every
/// untouched layer `j != K` pointer-identical) and relies on `CowMap` path-copying inside
/// Layer `K` so even a 15k-stroke single-layer canvas never clones untouched entries or buckets.
#[derive(Clone)]
struct LayerSpatialState {
    entries: CowMap<SceneObject, IndexedEntry>,
    /// Octave-bucketed direct spatial grid: `(extent_bit, gy, gx) -> DirectBucket`.
    direct_grid: CowMap<(u8, i128, i128), DirectBucket>,
    /// Sparse `8×8` micro-summary nodes belonging strictly to this layer (`0..=MAX_SUMMARY_LEVEL`).
    summary_nodes: CowMap<SummaryKey, LayerSummarySlot>,
    /// Exact union world bounds of all currently visible objects on this layer.
    visible_bounds: Option<WorldRect>,
    /// Exact union world bounds of currently visible objects per `leaf_level` (`0..=MAX_SUMMARY_LEVEL`)
    /// so empty tiles outside localized deep-zoom clusters skip `summary_nodes` BFS in O(1) (`EW24-05`).
    leaf_level_bounds: BTreeMap<u8, WorldRect>,
    /// Exact count of visible indexed objects on this layer.
    object_count: usize,
    /// Exact count of visible indexed objects per `extent_bit` (`0..=119`, padded to 128).
    bit_counts: [u32; 128],
    /// Populated extent-bit mask: bit `b` set iff `bit_counts[b] > 0`.
    populated_bits: u128,
    /// Exact count of `(extent_bit, gy, gx)` direct-grid bucket references on this layer.
    total_references: usize,
}

impl Default for LayerSpatialState {
    fn default() -> Self {
        Self {
            entries: CowMap::new(),
            direct_grid: CowMap::new(),
            summary_nodes: CowMap::new(),
            visible_bounds: None,
            leaf_level_bounds: BTreeMap::new(),
            object_count: 0,
            bit_counts: [0; 128],
            populated_bits: 0,
            total_references: 0,
        }
    }
}

struct DirtySummaries {
    by_layer: [BTreeSet<SummaryKey>; LAYER_COUNT],
}

impl Default for DirtySummaries {
    fn default() -> Self {
        Self { by_layer: std::array::from_fn(|_| BTreeSet::new()) }
    }
}

impl LayerSpatialState {
    fn add_to_grids(&mut self, entry: &IndexedEntry, dirty_layer: &mut BTreeSet<SummaryKey>) {
        let b = usize::from(entry.extent_bit);
        let (gx0, gx1, gy0, gy1) = direct_cell_range(entry.rect, entry.extent_bit);
        for gy in gy0..=gy1 {
            for gx in gx0..=gx1 {
                let key = (entry.extent_bit, gy, gx);
                if let Some(bucket) = self.direct_grid.get_mut(&key) {
                    bucket.push(entry.object, entry.rect, entry.polyline_chunks.clone());
                } else {
                    self.direct_grid.insert(key, DirectBucket::new(entry.object, entry.rect, entry.polyline_chunks.clone()));
                }
                self.total_references = self.total_references.saturating_add(1);
            }
        }
        self.visible_bounds = Some(match self.visible_bounds {
            Some(existing) => existing.union(&entry.rect),
            None => entry.rect,
        });
        let lvl = entry.leaf_level.min(MAX_SUMMARY_LEVEL);
        self.leaf_level_bounds.entry(lvl).and_modify(|existing| *existing = existing.union(&entry.rect)).or_insert(entry.rect);
        self.object_count = self.object_count.saturating_add(1);
        if let Some(bc) = self.bit_counts.get_mut(b) {
            *bc = bc.saturating_add(1);
            if b < 128 {
                self.populated_bits |= 1_u128 << b;
            }
        }
        // Objects with `leaf_level == MAX_SUMMARY_LEVEL` (`extent_bit >= 96`) are always queried
        // directly at every zoom/pitch (`cut_level <= MAX_SUMMARY_LEVEL`) and have no parent node.
        if entry.leaf_level < MAX_SUMMARY_LEVEL {
            let leaf_key = summary_cell_for_rect(entry.rect, entry.leaf_level);
            if let Some(slot) = self.summary_nodes.get_mut(&leaf_key) {
                slot.leaves.insert(entry.object, ());
            } else {
                let mut slot = LayerSummarySlot::default();
                slot.leaves.insert(entry.object, ());
                self.summary_nodes.insert(leaf_key, slot);
            }
            self.mark_summary_chain_dirty(leaf_key, dirty_layer, true);
        }
    }

    fn remove_from_grids(&mut self, entry: &IndexedEntry, dirty_layer: &mut BTreeSet<SummaryKey>) {
        let b = usize::from(entry.extent_bit);
        let (gx0, gx1, gy0, gy1) = direct_cell_range(entry.rect, entry.extent_bit);
        for gy in gy0..=gy1 {
            for gx in gx0..=gx1 {
                let key = (entry.extent_bit, gy, gx);
                let mut remove_bucket = false;
                if let Some(bucket) = self.direct_grid.get_mut(&key)
                    && bucket.remove(entry.object).is_some()
                {
                    self.total_references = self.total_references.saturating_sub(1);
                    remove_bucket = bucket.is_empty();
                }
                if remove_bucket {
                    self.direct_grid.remove(&key);
                }
            }
        }
        self.object_count = self.object_count.saturating_sub(1);
        if self.object_count == 0 {
            self.visible_bounds = None;
        } else if self.visible_bounds.is_some_and(|lb| rect_touches_boundary(&entry.rect, &lb)) {
            let mut iter = self.direct_grid.values();
            self.visible_bounds = iter.next().map(|first| iter.fold(first.bounds, |acc, bucket| acc.union(&bucket.bounds)));
        }
        if let Some(bc) = self.bit_counts.get_mut(b) {
            *bc = bc.saturating_sub(1);
            if *bc == 0 && b < 128 {
                self.populated_bits &= !(1_u128 << b);
            }
        }
        let lvl = entry.leaf_level.min(MAX_SUMMARY_LEVEL);
        let b0 = usize::from(lvl).saturating_mul(3).min(EXTENT_BIT_COUNT.saturating_sub(1));
        let b1 = if lvl == MAX_SUMMARY_LEVEL { EXTENT_BIT_COUNT.saturating_sub(1) } else { b0.saturating_add(2).min(EXTENT_BIT_COUNT.saturating_sub(1)) };
        let lvl_has_any = (b0..=b1).any(|bit| self.bit_counts.get(bit).copied().unwrap_or(0) > 0);
        if !lvl_has_any {
            self.leaf_level_bounds.remove(&lvl);
        } else if self.leaf_level_bounds.get(&lvl).is_some_and(|lb| rect_touches_boundary(&entry.rect, lb)) {
            let mut acc: Option<WorldRect> = None;
            for (_, bucket) in self.direct_grid.range((b0 as u8, i128::MIN, i128::MIN)..=(b1 as u8, i128::MAX, i128::MAX)) {
                acc = Some(match acc {
                    Some(cur) => cur.union(&bucket.bounds),
                    None => bucket.bounds,
                });
            }
            if let Some(rect) = acc {
                self.leaf_level_bounds.insert(lvl, rect);
            } else {
                self.leaf_level_bounds.remove(&lvl);
            }
        }
        if entry.leaf_level < MAX_SUMMARY_LEVEL {
            let leaf_key = summary_cell_for_rect(entry.rect, entry.leaf_level);
            if let Some(slot) = self.summary_nodes.get_mut(&leaf_key) {
                slot.leaves.remove(&entry.object);
            }
            self.mark_summary_chain_dirty(leaf_key, dirty_layer, false);
        }
    }

    fn mark_summary_chain_dirty(&mut self, leaf: SummaryKey, dirty_layer: &mut BTreeSet<SummaryKey>, adding: bool) {
        let mut cur = leaf;
        loop {
            dirty_layer.insert(cur);
            let Some((parent_key, sub_idx)) = cur.parent() else {
                break;
            };
            if adding {
                let mask_bit = 1_u64 << sub_idx;
                let needs_set = self.summary_nodes.get(&parent_key).is_none_or(|ps| (ps.child_mask & mask_bit) == 0);
                if needs_set {
                    if let Some(pslot) = self.summary_nodes.get_mut(&parent_key) {
                        pslot.child_mask |= mask_bit;
                    } else {
                        self.summary_nodes.insert(parent_key, LayerSummarySlot { child_mask: mask_bit, ..Default::default() });
                    }
                }
            }
            cur = parent_key;
        }
    }

    fn recompute_summary_node(&mut self, world: &WorldState, key: SummaryKey, layer: u8) {
        let (leaves_empty, new_mask, children_summary, total_pixel) = {
            let Some(slot) = self.summary_nodes.get(&key) else {
                return;
            };
            let leaves_empty = slot.leaves.is_empty();
            let old_mask = slot.child_mask;

            let mut new_mask = 0u64;
            let mut child_min_rev = u64::MAX;
            let mut child_max_rev = 0u64;
            let mut child_count = 0u32;
            let mut child_cells: Vec<(u8, [f32; 4])> = Vec::new();
            let mut child_ordered: Vec<(u64, u8, [f32; 4])> = Vec::new();

            if key.level > 0 {
                let mut m = old_mask;
                while m != 0 {
                    let sub = m.trailing_zeros() as u8;
                    m &= m - 1;
                    let Some(ckey) = key.child(sub) else { continue };
                    let Some(cslot) = self.summary_nodes.get(&ckey) else {
                        continue;
                    };
                    let Some((min_r, max_r, count, px)) = cslot.total_pixel else {
                        continue;
                    };
                    new_mask |= 1_u64 << sub;
                    child_min_rev = child_min_rev.min(min_r);
                    child_max_rev = child_max_rev.max(max_r);
                    child_count = child_count.saturating_add(count);
                    if px[3] > 0.0 {
                        child_cells.push((sub, px));
                        child_ordered.push((max_r, sub, px));
                    }
                }
            }

            let children_summary = (child_count > 0).then_some(SummaryEpoch {
                layer,
                min_rev: child_min_rev,
                max_rev: child_max_rev,
                object_count: child_count,
                cells: child_cells,
            });

            let mut leaf_items: Vec<(ChronologicalKey, SceneObject)> = Vec::with_capacity(slot.leaves.len());
            for obj in slot.leaves.keys() {
                if let Some(e) = self.entries.get(obj)
                    && e.visible
                    && e.layer == layer
                {
                    leaf_items.push((ChronologicalKey::entry(e), *obj));
                }
            }
            leaf_items.sort_unstable_by_key(|(k, _)| *k);

            let mut total_pixel: Option<(u64, u64, u32, [f32; 4])> = None;
            if child_count > 0 || !leaf_items.is_empty() {
                let mut grid = [[0.0f32; 4]; 64];
                let mut min_rev = child_min_rev;
                let mut max_rev = child_max_rev;
                let count = child_count.saturating_add(leaf_items.len() as u32);
                for &(ckey, _) in &leaf_items {
                    min_rev = min_rev.min(ckey.created_rev);
                    max_rev = max_rev.max(ckey.created_rev);
                }
                child_ordered.sort_unstable_by_key(|&(rev, sub, _)| (rev, sub));
                let mut c_idx = 0usize;
                let mut l_idx = 0usize;
                while c_idx < child_ordered.len() || l_idx < leaf_items.len() {
                    let take_child = match (child_ordered.get(c_idx), leaf_items.get(l_idx)) {
                        (Some(&(c_rev, _, _)), Some(&(l_key, _))) => c_rev <= l_key.created_rev,
                        (Some(_), None) => true,
                        (None, _) => false,
                    };
                    if take_child {
                        if let Some(&(_, sub, px)) = child_ordered.get(c_idx)
                            && let Some(dst) = grid.get_mut(usize::from(sub))
                        {
                            let inv = 1.0 - px[3];
                            dst[0] = (px[0] + dst[0] * inv).clamp(0.0, 1.0);
                            dst[1] = (px[1] + dst[1] * inv).clamp(0.0, 1.0);
                            dst[2] = (px[2] + dst[2] * inv).clamp(0.0, 1.0);
                            dst[3] = (px[3] + dst[3] * inv).clamp(0.0, 1.0);
                        }
                        c_idx += 1;
                    } else {
                        if let Some(&(_, obj)) = leaf_items.get(l_idx) {
                            self.splat_object_into_grid(world, obj, key, &mut grid);
                        }
                        l_idx += 1;
                    }
                }
                let mut sum = [0.0f32; 4];
                for px in &grid {
                    sum[0] += px[0];
                    sum[1] += px[1];
                    sum[2] += px[2];
                    sum[3] += px[3];
                }
                let avg = [sum[0] / 64.0, sum[1] / 64.0, sum[2] / 64.0, sum[3] / 64.0];
                if avg[3] > 0.0 || count > 0 {
                    total_pixel = Some((min_rev, max_rev, count, avg));
                }
            }

            (leaves_empty, new_mask, children_summary, total_pixel)
        };

        if leaves_empty && new_mask == 0 {
            self.summary_nodes.remove(&key);
            if let Some((pkey, sub)) = key.parent() {
                let mask_bit = 1_u64 << sub;
                if self.summary_nodes.get(&pkey).is_some_and(|ps| (ps.child_mask & mask_bit) != 0)
                    && let Some(pslot) = self.summary_nodes.get_mut(&pkey)
                {
                    pslot.child_mask &= !mask_bit;
                }
            }
        } else if let Some(slot) = self.summary_nodes.get_mut(&key) {
            slot.child_mask = new_mask;
            slot.children_summary = children_summary;
            slot.total_pixel = total_pixel;
        }
    }

    fn splat_object_into_grid(&self, world: &WorldState, obj: SceneObject, key: SummaryKey, grid: &mut [[f32; 4]; 64]) {
        let Some(entry) = self.entries.get(&obj) else {
            return;
        };
        let cell_rect = key.world_rect();
        let sub_span = SummaryKey::subcell_span(key.level);
        if sub_span <= 0 {
            return;
        }
        let sx0 = (entry.rect.min_x - cell_rect.min_x).div_euclid(sub_span).clamp(0, 7) as usize;
        let sx1 = (entry.rect.max_x - cell_rect.min_x).div_euclid(sub_span).clamp(0, 7) as usize;
        let sy0 = (entry.rect.min_y - cell_rect.min_y).div_euclid(sub_span).clamp(0, 7) as usize;
        let sy1 = (entry.rect.max_y - cell_rect.min_y).div_euclid(sub_span).clamp(0, 7) as usize;
        let sub_f = sub_span as f64;
        let coverage_ratio = ((entry.rect.max_extent_ticks() as f64) / sub_f).clamp(0.05, 1.0) as f32;

        match obj {
            SceneObject::Stroke(id) => {
                let Some(shared) = world.strokes.get(&id) else {
                    return;
                };
                let stroke = &shared.stroke;
                let opacity = stroke.brush.as_deref().map_or(stroke.color.rgba[3], |b| b.opacity * stroke.color.rgba[3]).clamp(0.0, 1.0);
                let behind = stroke.brush.as_deref().is_some_and(|b| b.behind && !stroke.erase);
                let preserve_alpha = stroke.preserve_alpha;
                let k = (opacity * coverage_ratio).clamp(0.0, 1.0);
                for sy in sy0..=sy1 {
                    for sx in sx0..=sx1 {
                        let Some(dst) = grid.get_mut(sy * 8 + sx) else { continue };
                        if stroke.erase {
                            if preserve_alpha {
                                continue;
                            }
                            for ch in dst.iter_mut() {
                                *ch *= 1.0 - k;
                            }
                        } else if behind {
                            if preserve_alpha {
                                continue;
                            }
                            let inv = 1.0 - dst[3];
                            let sa = k;
                            dst[0] += stroke.color.rgba[0] * sa * inv;
                            dst[1] += stroke.color.rgba[1] * sa * inv;
                            dst[2] += stroke.color.rgba[2] * sa * inv;
                            dst[3] += sa * inv;
                        } else if preserve_alpha {
                            let dst_a = dst[3].clamp(0.0, 1.0);
                            if dst_a <= 1e-6 {
                                continue;
                            }
                            let inv = 1.0 - k;
                            dst[0] = ((stroke.color.rgba[0] * dst_a) * k + dst[0] * inv).clamp(0.0, dst_a);
                            dst[1] = ((stroke.color.rgba[1] * dst_a) * k + dst[1] * inv).clamp(0.0, dst_a);
                            dst[2] = ((stroke.color.rgba[2] * dst_a) * k + dst[2] * inv).clamp(0.0, dst_a);
                        } else {
                            let inv = 1.0 - k;
                            dst[0] = stroke.color.rgba[0] * k + dst[0] * inv;
                            dst[1] = stroke.color.rgba[1] * k + dst[1] * inv;
                            dst[2] = stroke.color.rgba[2] * k + dst[2] * inv;
                            dst[3] = k + dst[3] * inv;
                        }
                    }
                }
            }
            SceneObject::Media(id) => {
                // Neutral subtle placeholder color for sub-pixel media clusters until zoomed closer.
                let preserve_alpha = world.media.get(&id).is_some_and(|m| m.media.preserve_alpha);
                let k = (0.5 * coverage_ratio).clamp(0.0, 1.0);
                let inv = 1.0 - k;
                for sy in sy0..=sy1 {
                    for sx in sx0..=sx1 {
                        let Some(dst) = grid.get_mut(sy * 8 + sx) else { continue };
                        if preserve_alpha {
                            let dst_a = dst[3].clamp(0.0, 1.0);
                            if dst_a <= 1e-6 {
                                continue;
                            }
                            dst[0] = ((0.5 * dst_a) * k + dst[0] * inv).clamp(0.0, dst_a);
                            dst[1] = ((0.5 * dst_a) * k + dst[1] * inv).clamp(0.0, dst_a);
                            dst[2] = ((0.5 * dst_a) * k + dst[2] * inv).clamp(0.0, dst_a);
                        } else {
                            dst[0] = 0.5 * k + dst[0] * inv;
                            dst[1] = 0.5 * k + dst[1] * inv;
                            dst[2] = 0.5 * k + dst[2] * inv;
                            dst[3] = k + dst[3] * inv;
                        }
                    }
                }
            }
            SceneObject::Patch(id) => {
                let Some(shared) = world.patches.get(&id) else {
                    return;
                };
                let preserve_alpha = shared.patch.preserve_alpha;
                match &shared.patch.kind {
                    PatchKind::Fill { color, .. } => {
                        let k = (color.rgba[3] * coverage_ratio).clamp(0.0, 1.0);
                        let inv = 1.0 - k;
                        for sy in sy0..=sy1 {
                            for sx in sx0..=sx1 {
                                let Some(dst) = grid.get_mut(sy * 8 + sx) else { continue };
                                if preserve_alpha {
                                    let dst_a = dst[3].clamp(0.0, 1.0);
                                    if dst_a <= 1e-6 {
                                        continue;
                                    }
                                    dst[0] = ((color.rgba[0] * dst_a) * k + dst[0] * inv).clamp(0.0, dst_a);
                                    dst[1] = ((color.rgba[1] * dst_a) * k + dst[1] * inv).clamp(0.0, dst_a);
                                    dst[2] = ((color.rgba[2] * dst_a) * k + dst[2] * inv).clamp(0.0, dst_a);
                                } else {
                                    dst[0] = color.rgba[0] * k + dst[0] * inv;
                                    dst[1] = color.rgba[1] * k + dst[1] * inv;
                                    dst[2] = color.rgba[2] * k + dst[2] * inv;
                                    dst[3] = k + dst[3] * inv;
                                }
                            }
                        }
                    }
                    PatchKind::Blend { .. } => {
                        // Blend patches smudge existing layer paint without an inline flat color;
                        // avoid stamping synthetic gray onto uninked overview sub-cells.
                    }
                }
            }
        }
    }

    fn for_each_direct_bucket<F>(&self, query_rect: WorldRect, direct_min_bit: u8, mut f: F) -> bool
    where
        F: FnMut(&DirectBucket) -> bool,
    {
        if direct_min_bit >= 128 {
            return false;
        }
        let Some(layer_bounds) = self.visible_bounds else {
            return false;
        };
        let min_x = query_rect.min_x.max(layer_bounds.min_x);
        let max_x = query_rect.max_x.min(layer_bounds.max_x);
        let min_y = query_rect.min_y.max(layer_bounds.min_y);
        let max_y = query_rect.max_y.min(layer_bounds.max_y);
        if min_x > max_x || min_y > max_y {
            return false;
        }
        let clamped = WorldRect { min_x, min_y, max_x, max_y };
        let mut bits = self.populated_bits >> direct_min_bit;
        let mut bit = direct_min_bit;
        while bits != 0 {
            let tz = bits.trailing_zeros() as u8;
            bit = bit.saturating_add(tz);
            bits >>= tz;
            let (gx0, gx1, gy0, gy1) = direct_cell_range(clamped, bit);
            let nx = gx1.saturating_sub(gx0).saturating_add(1);
            let ny = gy1.saturating_sub(gy0).saturating_add(1);
            if nx > 0 && ny > 0 {
                if nx.saturating_mul(ny) <= 8 {
                    for gy in gy0..=gy1 {
                        for gx in gx0..=gx1 {
                            if let Some(bucket) = self.direct_grid.get(&(bit, gy, gx))
                                && bucket.bounds.intersects(&query_rect)
                                && f(bucket)
                            {
                                return true;
                            }
                        }
                    }
                } else if ny <= 16 {
                    for gy in gy0..=gy1 {
                        for (_, bucket) in self.direct_grid.range((bit, gy, gx0)..=(bit, gy, gx1)) {
                            if bucket.bounds.intersects(&query_rect) && f(bucket) {
                                return true;
                            }
                        }
                    }
                } else {
                    for (&(_, _, gx), bucket) in self.direct_grid.range((bit, gy0, gx0)..=(bit, gy1, gx1)) {
                        if gx >= gx0 && gx <= gx1 && bucket.bounds.intersects(&query_rect) && f(bucket) {
                            return true;
                        }
                    }
                }
            }
            bits >>= 1;
            bit = bit.saturating_add(1);
        }
        false
    }

    fn has_subpixel_bounds_intersecting(&self, cut_level: u8, rect: WorldRect) -> bool {
        let direct_min_bit = cut_level.saturating_mul(3);
        let subpixel_mask = if direct_min_bit >= 128 { u128::MAX } else { (1_u128 << direct_min_bit) - 1 };
        if (self.populated_bits & subpixel_mask) == 0 {
            return false;
        }
        self.leaf_level_bounds.range(..cut_level).any(|(_, b)| b.intersects(&rect))
    }

    fn rect_has_content(&self, rect: WorldRect, lod: u8) -> bool {
        if self.object_count == 0 || !self.visible_bounds.is_some_and(|lb| lb.intersects(&rect)) {
            return false;
        }
        let tile_bit = floor_log2_u128(pixel_ticks(lod).max(1) as u128);
        let cut_level = (tile_bit / 3).min(MAX_SUMMARY_LEVEL);
        let direct_min_bit = cut_level.saturating_mul(3);

        if self.for_each_direct_bucket(rect, direct_min_bit, |bucket| bucket.any_intersects(&rect)) {
            return true;
        }

        if cut_level == 0 || self.summary_nodes.is_empty() || !self.has_subpixel_bounds_intersecting(cut_level, rect) {
            return false;
        }
        let start_level = cut_level.saturating_add(2).min(MAX_SUMMARY_LEVEL);
        let span = SummaryKey::cell_span(start_level);
        let cx0 = rect.min_x.div_euclid(span);
        let cx1 = rect.max_x.div_euclid(span);
        let cy0 = rect.min_y.div_euclid(span);
        let cy1 = rect.max_y.div_euclid(span);
        let mut frontier = VecDeque::new();
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                let skey = SummaryKey { level: start_level, cx, cy };
                if self.summary_nodes.contains_key(&skey) {
                    frontier.push_back(skey);
                }
            }
        }
        let mut visited = 0usize;
        while let Some(skey) = frontier.pop_front() {
            let Some(slot) = self.summary_nodes.get(&skey) else {
                continue;
            };
            visited += 1;
            if skey.level == cut_level || visited + frontier.len() >= MAX_SUMMARY_NODES_PER_TILE {
                if skey.level == cut_level {
                    if slot.children_summary.as_ref().is_some_and(|ep| !ep.cells.is_empty()) {
                        return true;
                    }
                } else if self.has_capped_subpixel_summary(skey, cut_level) {
                    return true;
                }
                continue;
            }
            let mut m = slot.child_mask;
            while m != 0 {
                let sub = m.trailing_zeros() as u8;
                m &= m - 1;
                if let Some(child) = skey.child(sub)
                    && child.world_rect().intersects(&rect)
                    && self.summary_nodes.contains_key(&child)
                {
                    frontier.push_back(child);
                }
            }
        }
        false
    }

    fn query_summaries_for_rect(&self, rect: WorldRect, cut_level: u8, layer: u8, summaries: &mut Vec<(SummaryKey, SummaryEpoch)>) -> usize {
        let start_level = cut_level.saturating_add(2).min(MAX_SUMMARY_LEVEL);
        let span = SummaryKey::cell_span(start_level);
        let cx0 = rect.min_x.div_euclid(span);
        let cx1 = rect.max_x.div_euclid(span);
        let cy0 = rect.min_y.div_euclid(span);
        let cy1 = rect.max_y.div_euclid(span);
        let mut frontier = VecDeque::new();
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                let skey = SummaryKey { level: start_level, cx, cy };
                if self.summary_nodes.contains_key(&skey) {
                    frontier.push_back(skey);
                }
            }
        }
        let mut visited = 0usize;
        while let Some(skey) = frontier.pop_front() {
            let Some(slot) = self.summary_nodes.get(&skey) else {
                continue;
            };
            visited += 1;
            if skey.level == cut_level || visited + frontier.len() >= MAX_SUMMARY_NODES_PER_TILE {
                if skey.level == cut_level {
                    if let Some(epoch) = &slot.children_summary
                        && !epoch.cells.is_empty()
                    {
                        summaries.push((skey, epoch.clone()));
                    }
                } else {
                    self.collect_capped_subpixel_summary(skey, cut_level, layer, summaries);
                }
                continue;
            }
            let mut m = slot.child_mask;
            while m != 0 {
                let sub = m.trailing_zeros() as u8;
                m &= m - 1;
                if let Some(child) = skey.child(sub)
                    && child.world_rect().intersects(&rect)
                    && self.summary_nodes.contains_key(&child)
                {
                    frontier.push_back(child);
                }
            }
        }
        visited
    }

    fn collect_capped_subpixel_summary(&self, key: SummaryKey, cut_level: u8, layer: u8, out: &mut Vec<(SummaryKey, SummaryEpoch)>) {
        let Some(slot) = self.summary_nodes.get(&key) else {
            return;
        };
        if key.level <= cut_level {
            if let Some(epoch) = &slot.children_summary
                && !epoch.cells.is_empty()
            {
                out.push((key, epoch.clone()));
            }
            return;
        }
        let mut min_rev = u64::MAX;
        let mut max_rev = 0u64;
        let mut object_count = 0u32;
        let mut cells = Vec::new();
        let mut m = slot.child_mask;
        while m != 0 {
            let sub = m.trailing_zeros() as u8;
            m &= m - 1;
            let Some(child) = key.child(sub) else { continue };
            let Some(cslot) = self.summary_nodes.get(&child) else {
                continue;
            };
            if let Some(epoch) = &cslot.children_summary {
                let px = epoch.average_pixel();
                if px[3] > 0.0 {
                    min_rev = min_rev.min(epoch.min_rev);
                    max_rev = max_rev.max(epoch.max_rev);
                    object_count = object_count.saturating_add(epoch.object_count);
                    cells.push((sub, px));
                }
            }
        }
        if !cells.is_empty() {
            out.push((key, SummaryEpoch { layer, min_rev, max_rev, object_count, cells }));
        }
    }

    fn has_capped_subpixel_summary(&self, key: SummaryKey, cut_level: u8) -> bool {
        let Some(slot) = self.summary_nodes.get(&key) else {
            return false;
        };
        if key.level <= cut_level {
            return slot.children_summary.as_ref().is_some_and(|ep| !ep.cells.is_empty());
        }
        let mut m = slot.child_mask;
        while m != 0 {
            let sub = m.trailing_zeros() as u8;
            m &= m - 1;
            let Some(child) = key.child(sub) else { continue };
            if let Some(epoch) = self.summary_nodes.get(&child).and_then(|s| s.children_summary.as_ref())
                && epoch.average_pixel()[3] > 0.0
            {
                return true;
            }
        }
        false
    }

    fn collect_subtree_objects(&self, root: SummaryKey, layer: u8, out: &mut Vec<(ChronologicalKey, SceneObject)>, limit: usize) {
        let mut stack = Vec::new();
        if let Some(slot) = self.summary_nodes.get(&root) {
            let mut m = slot.child_mask;
            while m != 0 {
                let sub = m.trailing_zeros() as u8;
                m &= m - 1;
                if let Some(child) = root.child(sub) {
                    stack.push(child);
                }
            }
        }
        while let Some(k) = stack.pop() {
            if out.len() >= limit {
                return;
            }
            let Some(slot) = self.summary_nodes.get(&k) else {
                continue;
            };
            for &obj in slot.leaves.keys() {
                if let Some(e) = self.entries.get(&obj)
                    && e.visible
                    && e.layer == layer
                {
                    out.push((ChronologicalKey::entry(e), obj));
                    if out.len() >= limit {
                        return;
                    }
                }
            }
            let mut m = slot.child_mask;
            while m != 0 {
                let sub = m.trailing_zeros() as u8;
                m &= m - 1;
                if let Some(child) = k.child(sub) {
                    stack.push(child);
                }
            }
        }
    }
}

fn add_global_media_or_patch(
    visible_media: &mut CowMap<MediaId, WorldRect>,
    visible_patches: &mut CowMap<PatchId, WorldRect>,
    obj: SceneObject,
    rect: WorldRect,
) {
    match obj {
        SceneObject::Media(id) => {
            visible_media.insert(id, rect);
        }
        SceneObject::Patch(id) => {
            visible_patches.insert(id, rect);
        }
        SceneObject::Stroke(_) => {}
    }
}

fn remove_global_media_or_patch(visible_media: &mut CowMap<MediaId, WorldRect>, visible_patches: &mut CowMap<PatchId, WorldRect>, obj: SceneObject) {
    match obj {
        SceneObject::Media(id) => {
            visible_media.remove(&id);
        }
        SceneObject::Patch(id) => {
            visible_patches.remove(&id);
        }
        SceneObject::Stroke(_) => {}
    }
}

/// Copy-on-write per-layer world scene index with O(log N) incremental updates and
/// bounded sparse per-layer micro-summaries for cold-cache deep-zoom overviews.
#[derive(Clone)]
pub struct WorldSceneIndex {
    world: WorldState,
    /// Fast O(log N) lookup from any indexed object to its owning layer (`0..LAYER_COUNT`).
    object_layer: CowMap<SceneObject, u8>,
    /// Per-layer spatial state shared via `Arc`; mutating Layer `K` never touches Layers `j != K`.
    layers: [Arc<LayerSpatialState>; LAYER_COUNT],
    /// COW-shared sparse map of currently visible media items for O(#media) viewport discovery.
    visible_media: CowMap<MediaId, WorldRect>,
    /// COW-shared sparse map of currently visible raster patches for O(#patches) viewport discovery.
    visible_patches: CowMap<PatchId, WorldRect>,
}

impl WorldSceneIndex {
    pub fn new(world: &WorldState) -> Result<Self> {
        world.validate().map_err(|e| err(e.to_string()))?;
        let mut idx = Self {
            world: world.clone(),
            object_layer: CowMap::new(),
            layers: std::array::from_fn(|_| Arc::new(LayerSpatialState::default())),
            visible_media: CowMap::new(),
            visible_patches: CowMap::new(),
        };
        let mut dirty = DirtySummaries::default();
        for (&id, shared) in &world.strokes {
            idx.index_stroke(id, shared, &mut dirty)?;
        }
        for (&id, shared) in &world.media {
            idx.index_media(id, shared, &mut dirty)?;
        }
        for (&id, shared) in &world.patches {
            idx.index_patch(id, shared, &mut dirty)?;
        }
        idx.rebuild_dirty_summaries(dirty);
        Ok(idx)
    }

    pub fn world(&self) -> &WorldState {
        &self.world
    }

    pub fn layers(&self) -> &[WorldLayer; LAYER_COUNT] {
        &self.world.layers
    }

    pub fn layer(&self, layer: u8) -> Option<&WorldLayer> {
        self.world.layers.get(usize::from(layer))
    }

    pub fn layer_order(&self) -> &[u8; LAYER_COUNT] {
        &self.world.layer_order
    }

    pub fn layers_revision(&self) -> u64 {
        self.world.layers_revision
    }

    /// Raw allocation address of `layer`'s shared per-layer spatial state (`None` if out of bounds).
    pub fn layer_state_ptr(&self, layer: u8) -> Option<usize> {
        self.layers.get(usize::from(layer)).map(|arc| Arc::as_ptr(arc) as usize)
    }

    /// Returns `true` iff `self` and `other` share the exact same per-layer `Arc` allocation for `layer`.
    pub fn layers_ptr_eq(&self, other: &Self, layer: u8) -> bool {
        let idx = usize::from(layer);
        self.layers.get(idx).zip(other.layers.get(idx)).is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }

    /// Returns `true` iff `self` and `other` share the exact same `visible_media` COW root.
    pub fn visible_media_ptr_eq(&self, other: &Self) -> bool {
        self.visible_media.root_ptr_eq(&other.visible_media)
    }

    /// Returns `true` iff `self` and `other` share the exact same `visible_patches` COW root.
    pub fn visible_patches_ptr_eq(&self, other: &Self) -> bool {
        self.visible_patches.root_ptr_eq(&other.visible_patches)
    }

    /// Exact count of currently visible indexed objects (strokes, media, patches) on `layer`.
    pub fn layer_object_count(&self, layer: u8) -> usize {
        self.layers.get(usize::from(layer)).map_or(0, |l| l.object_count)
    }

    /// Bitmask of layers that currently contain at least one visible indexed object anywhere on the canvas.
    pub fn populated_layer_mask(&self) -> u8 {
        let mut mask = 0u8;
        for (l, layer_state) in self.layers.iter().enumerate() {
            if layer_state.object_count > 0 {
                mask |= 1u8 << l;
            }
        }
        mask
    }

    pub fn indexed_references(&self) -> usize {
        self.layers.iter().fold(0usize, |acc, l| acc.saturating_add(l.total_references))
    }

    pub fn entry(&self, obj: SceneObject) -> Option<&IndexedEntry> {
        let layer = *self.object_layer.get(&obj)?;
        self.layers.get(usize::from(layer))?.entries.get(&obj)
    }

    /// Bounded lookup of any visible indexed objects intersecting `rect` regardless of
    /// scale/pitch (including sub-pixel deep-zoom objects summarized at overview scale).
    pub fn query_rect_any(&self, rect: WorldRect, limit: usize) -> Vec<SceneObject> {
        let mut out = Vec::new();
        if limit == 0 {
            return out;
        }
        for layer_state in &self.layers {
            if out.len() >= limit {
                break;
            }
            if layer_state.object_count == 0 || !layer_state.visible_bounds.is_some_and(|lb| lb.intersects(&rect)) {
                continue;
            }
            for (&obj, entry) in layer_state.entries.iter() {
                if out.len() >= limit {
                    break;
                }
                if entry.visible && entry.rect.intersects(&rect) && chunks_intersect(entry.polyline_chunks.as_deref(), &rect) {
                    out.push(obj);
                }
            }
        }
        out
    }

    /// Incrementally apply one `AcceptedOp` in O(log N) COW time, updating only the touched
    /// layer's direct cells and dirtying `<= 33` summary ancestor cells on that layer.
    /// Returns per-layer dirty delta; `Edit::UpdateLayer` and `Edit::ReorderLayers`
    /// emit an empty [`SceneDirtyDelta`] (zero tile invalidations and zero layer `Arc` clones).
    pub fn apply_accepted(&mut self, event: &AcceptedOp) -> Result<SceneDirtyDelta> {
        let mut dirty = DirtySummaries::default();
        let delta = self.apply_accepted_deferred(event, &mut dirty)?;
        self.rebuild_dirty_summaries(dirty);
        Ok(delta)
    }

    fn apply_accepted_deferred(&mut self, event: &AcceptedOp, dirty: &mut DirtySummaries) -> Result<SceneDirtyDelta> {
        let applied = self.world.apply(event).map_err(|e| err(e.to_string()))?;
        let mut delta = SceneDirtyDelta::default();
        if applied == Applied::Duplicate {
            return Ok(delta);
        }
        match &event.op.action {
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                if let Some(shared) = self.world.strokes.get_arc(&stroke.id).map(Arc::clone) {
                    let (layer, rect, visible) = self.index_stroke(stroke.id, &shared, dirty)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Edit::SetStrokeVisible { stroke, visible } => {
                if let Some((layer, rect)) = self.set_object_visible(SceneObject::Stroke(*stroke), *visible, event.revision, dirty) {
                    delta.push_rect(layer, rect);
                }
            }
            Edit::PlaceMedia { media } => {
                if let Some(shared) = self.world.media.get_arc(&media.id).map(Arc::clone) {
                    let (layer, rect, visible) = self.index_media(media.id, &shared, dirty)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Edit::SetMediaVisible { media, visible } => {
                if let Some((layer, rect)) = self.set_object_visible(SceneObject::Media(*media), *visible, event.revision, dirty) {
                    delta.push_rect(layer, rect);
                }
            }
            Edit::AddPatch { patch } => {
                if let Some(shared) = self.world.patches.get_arc(&patch.id).map(Arc::clone) {
                    let (layer, rect, visible) = self.index_patch(patch.id, &shared, dirty)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Edit::SetPatchVisible { patch, visible } => {
                if let Some((layer, rect)) = self.set_object_visible(SceneObject::Patch(*patch), *visible, event.revision, dirty) {
                    delta.push_rect(layer, rect);
                }
            }
            // Per-layer GPU/CPU compositing applies opacity, blend mode, lock_alpha, and layer_order
            // at composite time: zero tile invalidation, zero CPU rasterizations, and zero layer clones!
            Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => {}
        }
        Ok(delta)
    }

    /// Incrementally advance or rewind this index to `target_rev` relative to `canonical`,
    /// returning per-layer dirty rects (powering catch-up playback without O(N) rebuilds).
    pub fn step_review_to(&mut self, canonical: &WorldState, target_rev: u64) -> Result<SceneDirtyDelta> {
        if canonical.canvas != self.world.canvas || target_rev > canonical.revision {
            return Err(err("Invalid incremental review target"));
        }
        let mut delta = SceneDirtyDelta::default();
        if target_rev == self.world.revision {
            return Ok(delta);
        }
        if target_rev > self.world.revision {
            let mut dirty = DirtySummaries::default();
            let res: Result<()> = (|| {
                while self.world.revision < target_rev {
                    let remaining = target_rev - self.world.revision;
                    let step = usize::try_from(remaining.min(MAX_EVENT_PAGE as u64)).unwrap_or(MAX_EVENT_PAGE);
                    let iter = canonical.iter_events_after(self.world.revision, step).map_err(|e| err(e.to_string()))?;
                    if iter.len() != step {
                        return Err(err("Review history missing expected events"));
                    }
                    for event in iter {
                        let ev_delta = self.apply_accepted_deferred(event, &mut dirty)?;
                        delta.merge(ev_delta);
                    }
                }
                Ok(())
            })();
            self.rebuild_dirty_summaries(dirty);
            res?;
            return Ok(delta);
        }
        // Rewind: only undo the exact events in `target_rev..self.world.revision` if small,
        // or rebuild cleanly if rewinding a huge jump.
        let steps = self.world.revision.saturating_sub(target_rev);
        if steps > 1024 {
            let replayed = canonical.replay_to(target_rev).map_err(|e| err(e.to_string()))?;
            *self = Self::new(&replayed)?;
            return Ok(SceneDirtyDelta::full_all_layers());
        }
        let replayed = canonical.replay_to(target_rev).map_err(|e| err(e.to_string()))?;
        let count = usize::try_from(steps).map_err(|_| err("Review rewind count overflow"))?;
        let undone = canonical.iter_events_after(target_rev, count).map_err(|e| err(e.to_string()))?;
        if undone.len() != count {
            return Err(err("Review rewind history missing expected events"));
        }
        let mut touched_strokes = BTreeSet::new();
        let mut touched_media = BTreeSet::new();
        let mut touched_patches = BTreeSet::new();
        for event in undone {
            match &event.op.action {
                Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                    touched_strokes.insert(stroke.id);
                }
                Edit::SetStrokeVisible { stroke, .. } => {
                    touched_strokes.insert(*stroke);
                }
                Edit::PlaceMedia { media } => {
                    touched_media.insert(media.id);
                }
                Edit::SetMediaVisible { media, .. } => {
                    touched_media.insert(*media);
                }
                Edit::AddPatch { patch } => {
                    touched_patches.insert(patch.id);
                }
                Edit::SetPatchVisible { patch, .. } => {
                    touched_patches.insert(*patch);
                }
                Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => {}
            }
        }
        self.world = replayed;
        let mut dirty = DirtySummaries::default();
        let res: Result<()> = (|| {
            for id in touched_strokes {
                let obj = SceneObject::Stroke(id);
                if let Some(old) = self.remove_entry(obj, &mut dirty)
                    && old.visible
                {
                    delta.push_rect(old.layer, old.rect);
                }
                if let Some(shared) = self.world.strokes.get_arc(&id).map(Arc::clone) {
                    let (layer, rect, visible) = self.index_stroke(id, &shared, &mut dirty)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            for id in touched_media {
                let obj = SceneObject::Media(id);
                if let Some(old) = self.remove_entry(obj, &mut dirty)
                    && old.visible
                {
                    delta.push_rect(old.layer, old.rect);
                }
                if let Some(shared) = self.world.media.get_arc(&id).map(Arc::clone) {
                    let (layer, rect, visible) = self.index_media(id, &shared, &mut dirty)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            for id in touched_patches {
                let obj = SceneObject::Patch(id);
                if let Some(old) = self.remove_entry(obj, &mut dirty)
                    && old.visible
                {
                    delta.push_rect(old.layer, old.rect);
                }
                if let Some(shared) = self.world.patches.get_arc(&id).map(Arc::clone) {
                    let (layer, rect, visible) = self.index_patch(id, &shared, &mut dirty)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Ok(())
        })();
        self.rebuild_dirty_summaries(dirty);
        res?;
        Ok(delta)
    }

    /// Incrementally reconcile a diverged history (e.g. peer-interleaved optimistic revision
    /// shifts or rollbacks) against `target` in-place without rebuilding unaffected objects,
    /// untouched layers, or summary pyramid nodes.
    ///
    /// - Returns `Ok(None)` when the diff cannot be walked within [`MAX_DIVERGED_EVENT_WALK`] or
    ///   crosses a canvas/owner/checkpoint boundary (caller should fall back to `Self::new(target)`).
    /// - Returns `Ok(Some(delta))` when reconciled in-place with exact per-layer dirty rects
    ///   (layer metadata/order-only changes produce an empty [`SceneDirtyDelta`]).
    /// - Returns `Err(_)` without mutating `self` if `target` fails validation (`HIC-14`).
    pub fn reconcile_diverged(&mut self, target: &WorldState) -> Result<Option<SceneDirtyDelta>> {
        let Some(plan) = self.plan_reconcile_diverged(target)? else {
            return Ok(None);
        };
        Ok(Some(self.apply_reconcile_plan(plan, target)))
    }

    /// Fallible read-only pre-pass for [`Self::reconcile_diverged`]: validates `target` and builds
    /// all replacement [`IndexedEntry`] values before any mutation or `Arc::make_mut` clone.
    pub(crate) fn plan_reconcile_diverged(&self, target: &WorldState) -> Result<Option<ReconcilePlan>> {
        if self.world.canvas != target.canvas || self.world.owner != target.owner || self.world.base_revision() != target.base_revision() {
            return Ok(None);
        }
        let base = self.world.base_revision();
        if self.world.revision < base || target.revision < base {
            return Ok(None);
        }

        let common_end = self.world.revision.min(target.revision);
        let mut first_diverged = common_end.saturating_add(1);
        let mut cursor = base;
        while cursor < common_end {
            let step = usize::try_from((common_end - cursor).min(MAX_EVENT_PAGE as u64)).unwrap_or(MAX_EVENT_PAGE);
            let Ok(old_iter) = self.world.iter_events_after(cursor, step) else {
                return Ok(None);
            };
            let Ok(new_iter) = target.iter_events_after(cursor, step) else {
                return Ok(None);
            };
            if old_iter.len() != step || new_iter.len() != step {
                return Ok(None);
            }
            let mut found = false;
            for (idx, (a, b)) in old_iter.zip(new_iter).enumerate() {
                if a.revision != b.revision || a.op.id != b.op.id {
                    first_diverged = cursor.saturating_add(idx as u64 + 1);
                    found = true;
                    break;
                }
            }
            if found {
                break;
            }
            cursor = cursor.saturating_add(step as u64);
        }

        if first_diverged > self.world.revision && first_diverged > target.revision {
            if base == 0
                || (self.world.schema == target.schema
                    && self.world.name == target.name
                    && self.world.strokes.len() == target.strokes.len()
                    && self.world.media.len() == target.media.len()
                    && self.world.patches.len() == target.patches.len()
                    && self.world.tours.len() == target.tours.len()
                    && self.world.layers_revision == target.layers_revision
                    && self.world.layer_order == target.layer_order
                    && self.world.layers == target.layers
                    && self.world.point_count() == target.point_count())
            {
                target.validate().map_err(|e| err(e.to_string()))?;
                return Ok(Some(ReconcilePlan { remove_objects: Vec::new(), insert_entries: Vec::new() }));
            }
            return Ok(None);
        }

        let start_after = first_diverged.saturating_sub(1);
        let old_rem = self.world.revision.saturating_sub(start_after);
        let new_rem = target.revision.saturating_sub(start_after);
        if old_rem.saturating_add(new_rem) > MAX_DIVERGED_EVENT_WALK {
            return Ok(None);
        }

        let mut touched_strokes = BTreeSet::new();
        let mut touched_media = BTreeSet::new();
        let mut touched_patches = BTreeSet::new();
        let mut collect_tail = |state: &WorldState| -> Option<()> {
            let rem = state.revision.saturating_sub(start_after);
            let count = usize::try_from(rem).ok()?;
            let iter = state.iter_events_after(start_after, count).ok()?;
            if iter.len() != count {
                return None;
            }
            for ev in iter {
                match &ev.op.action {
                    Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                        touched_strokes.insert(stroke.id);
                    }
                    Edit::SetStrokeVisible { stroke, .. } => {
                        touched_strokes.insert(*stroke);
                    }
                    Edit::PlaceMedia { media } => {
                        touched_media.insert(media.id);
                    }
                    Edit::SetMediaVisible { media, .. } => {
                        touched_media.insert(*media);
                    }
                    Edit::AddPatch { patch } => {
                        touched_patches.insert(patch.id);
                    }
                    Edit::SetPatchVisible { patch, .. } => {
                        touched_patches.insert(*patch);
                    }
                    Edit::UpdateLayer { .. } | Edit::ReorderLayers { .. } | Edit::Rename { .. } | Edit::PutTour { .. } | Edit::RemoveTour { .. } => {}
                }
            }
            Some(())
        };
        if collect_tail(&self.world).is_none() || collect_tail(target).is_none() {
            return Ok(None);
        }

        target.validate().map_err(|e| err(e.to_string()))?;
        let cap = touched_strokes.len().saturating_add(touched_media.len()).saturating_add(touched_patches.len());
        let mut remove_objects = Vec::with_capacity(cap);
        let mut insert_entries = Vec::with_capacity(cap);
        for id in touched_strokes {
            remove_objects.push(SceneObject::Stroke(id));
            if let Some(shared) = target.strokes.get(&id) {
                insert_entries.push(build_stroke_entry(id, shared)?);
            }
        }
        for id in touched_media {
            remove_objects.push(SceneObject::Media(id));
            if let Some(shared) = target.media.get(&id) {
                insert_entries.push(build_media_entry(id, shared)?);
            }
        }
        for id in touched_patches {
            remove_objects.push(SceneObject::Patch(id));
            if let Some(shared) = target.patches.get(&id) {
                insert_entries.push(build_patch_entry(id, shared)?);
            }
        }
        Ok(Some(ReconcilePlan { remove_objects, insert_entries }))
    }

    pub(crate) fn apply_reconcile_plan(&mut self, plan: ReconcilePlan, target: &WorldState) -> SceneDirtyDelta {
        self.world = target.clone();
        let mut delta = SceneDirtyDelta::default();
        let mut dirty = DirtySummaries::default();
        for obj in plan.remove_objects {
            if let Some(old) = self.remove_entry(obj, &mut dirty)
                && old.visible
            {
                delta.push_rect(old.layer, old.rect);
            }
        }
        for entry in plan.insert_entries {
            if entry.visible {
                delta.push_rect(entry.layer, entry.rect);
            }
            self.insert_entry(entry, &mut dirty);
        }
        self.rebuild_dirty_summaries(dirty);
        delta
    }

    fn index_stroke(&mut self, id: StrokeId, shared: &SharedStroke, dirty: &mut DirtySummaries) -> Result<(u8, WorldRect, bool)> {
        let entry = build_stroke_entry(id, shared)?;
        let out = (entry.layer, entry.rect, entry.visible);
        self.insert_entry(entry, dirty);
        Ok(out)
    }

    fn index_media(&mut self, id: MediaId, shared: &SharedMedia, dirty: &mut DirtySummaries) -> Result<(u8, WorldRect, bool)> {
        let entry = build_media_entry(id, shared)?;
        let out = (entry.layer, entry.rect, entry.visible);
        self.insert_entry(entry, dirty);
        Ok(out)
    }

    fn index_patch(&mut self, id: PatchId, shared: &SharedPatch, dirty: &mut DirtySummaries) -> Result<(u8, WorldRect, bool)> {
        let entry = build_patch_entry(id, shared)?;
        let out = (entry.layer, entry.rect, entry.visible);
        self.insert_entry(entry, dirty);
        Ok(out)
    }

    fn insert_entry(&mut self, entry: IndexedEntry, dirty: &mut DirtySummaries) {
        let obj = entry.object;
        let new_layer = entry.layer;
        if let Some(&old_layer) = self.object_layer.get(&obj)
            && old_layer != new_layer
        {
            let _ = self.remove_entry_from_layer(obj, old_layer, dirty);
        }
        if self.object_layer.get(&obj) != Some(&new_layer) {
            self.object_layer.insert(obj, new_layer);
        }
        let li = usize::from(new_layer);
        let (Some(layer_arc), Some(dirty_layer)) = (self.layers.get_mut(li), dirty.by_layer.get_mut(li)) else {
            return;
        };
        let layer_state = Arc::make_mut(layer_arc);
        let entry_arc = Arc::new(entry);
        if let Some(old) = layer_state.entries.insert_arc(obj, Arc::clone(&entry_arc))
            && old.visible
        {
            layer_state.remove_from_grids(&old, dirty_layer);
            remove_global_media_or_patch(&mut self.visible_media, &mut self.visible_patches, old.object);
        }
        if entry_arc.visible {
            layer_state.add_to_grids(&entry_arc, dirty_layer);
            add_global_media_or_patch(&mut self.visible_media, &mut self.visible_patches, entry_arc.object, entry_arc.rect);
        }
    }

    fn remove_entry(&mut self, obj: SceneObject, dirty: &mut DirtySummaries) -> Option<IndexedEntry> {
        let layer = self.object_layer.remove(&obj)?;
        self.remove_entry_from_layer(obj, layer, dirty)
    }

    fn remove_entry_from_layer(&mut self, obj: SceneObject, layer: u8, dirty: &mut DirtySummaries) -> Option<IndexedEntry> {
        let li = usize::from(layer);
        let layer_arc = self.layers.get_mut(li)?;
        let dirty_layer = dirty.by_layer.get_mut(li)?;
        if !layer_arc.entries.contains_key(&obj) {
            return None;
        }
        let layer_state = Arc::make_mut(layer_arc);
        let old = layer_state.entries.remove_arc(&obj)?;
        if old.visible {
            layer_state.remove_from_grids(&old, dirty_layer);
            remove_global_media_or_patch(&mut self.visible_media, &mut self.visible_patches, old.object);
        }
        Some(Arc::unwrap_or_clone(old))
    }

    fn set_object_visible(&mut self, obj: SceneObject, visible: bool, rev: u64, dirty: &mut DirtySummaries) -> Option<(u8, WorldRect)> {
        let layer = *self.object_layer.get(&obj)?;
        let li = usize::from(layer);
        let layer_arc = self.layers.get_mut(li)?;
        let dirty_layer = dirty.by_layer.get_mut(li)?;
        if !layer_arc.entries.contains_key(&obj) {
            return None;
        }
        let layer_state = Arc::make_mut(layer_arc);
        let entry_ref = layer_state.entries.get_mut(&obj)?;
        if entry_ref.visible == visible {
            entry_ref.changed_rev = rev;
            return None;
        }
        entry_ref.visible = visible;
        entry_ref.changed_rev = rev;
        let updated = entry_ref.clone();
        if visible {
            layer_state.add_to_grids(&updated, dirty_layer);
            add_global_media_or_patch(&mut self.visible_media, &mut self.visible_patches, updated.object, updated.rect);
        } else {
            layer_state.remove_from_grids(&updated, dirty_layer);
            remove_global_media_or_patch(&mut self.visible_media, &mut self.visible_patches, updated.object);
        }
        Some((updated.layer, updated.rect))
    }

    fn rebuild_dirty_summaries(&mut self, dirty: DirtySummaries) {
        for (l, keys) in dirty.by_layer.into_iter().enumerate() {
            if keys.is_empty() {
                continue;
            }
            let Some(layer_arc) = self.layers.get_mut(l) else {
                continue;
            };
            let layer_state = Arc::make_mut(layer_arc);
            let layer = l as u8;
            // `SummaryKey` orders by `level` ascending, so iterating `BTreeSet` processes strictly bottom-up!
            for key in keys {
                layer_state.recompute_summary_node(&self.world, key, layer);
            }
        }
    }

    /// Query all direct objects AND bounded sub-pixel per-layer micro-summaries intersecting `tile.physical_rect()`.
    /// Direct and summary sets are strictly disjoint (`extent_bit >= cut_level * 3` vs `< cut_level * 3`).
    pub fn query_tile(&self, tile: TileKey) -> TileQuery {
        self.query_rect_at_pitch(tile.physical_rect(), pixel_ticks(tile.lod))
    }

    /// Return a bitmask of layers (`1 << layer`) that contain at least one visible direct object
    /// or sub-pixel summary intersecting `tile.physical_rect()`.
    pub fn tile_populated_layer_mask(&self, tile: TileKey) -> u8 {
        let mut mask = 0u8;
        for (l, layer_state) in self.layers.iter().enumerate() {
            if layer_state.object_count > 0 && self.layer_tile_has_content(LayerTileKey::new(tile, l as u8)) {
                mask |= 1u8 << l;
            }
        }
        mask
    }

    /// Return `true` iff `key.tile.physical_rect()` contains any visible direct object or sub-pixel
    /// micro-summary on `key.layer`. Short-circuits on the first hit with zero wasted work on other layers.
    pub fn layer_tile_has_content(&self, key: LayerTileKey) -> bool {
        self.layer_rect_has_content(key.tile.physical_rect(), key.tile.lod, key.layer)
    }

    /// Return `true` iff `key.tile.logical_rect()` (excluding the 2-pixel bilinear apron) contains
    /// any visible direct object or sub-pixel micro-summary on `key.layer`. Used by overview-pin
    /// selection so empty neighbor tiles whose coarse apron merely grazes an adjacent stroke are
    /// not CPU-baked or pinned into the bounded overview cap.
    pub fn layer_tile_has_logical_content(&self, key: LayerTileKey) -> bool {
        self.layer_rect_has_content(key.tile.logical_rect(), key.tile.lod, key.layer)
    }

    /// Return `true` iff ANY visible indexed object (stroke, media, or raster patch) on `layer`
    /// intersects `rect` regardless of object scale/extent (including sub-pixel deep-zoom objects).
    /// Read-only query across all populated scale buckets (`EW24-07`).
    pub fn layer_rect_has_any_object(&self, layer: u8, rect: WorldRect) -> bool {
        let Some(layer_state) = self.layers.get(usize::from(layer)) else {
            return false;
        };
        if layer_state.object_count == 0 {
            return false;
        }
        layer_state.for_each_direct_bucket(rect, 0, |bucket| bucket.any_intersects(&rect))
    }

    fn layer_rect_has_content(&self, rect: WorldRect, lod: u8, layer: u8) -> bool {
        let Some(layer_state) = self.layers.get(usize::from(layer)) else {
            return false;
        };
        layer_state.rect_has_content(rect, lod)
    }

    /// Query direct objects AND bounded sub-pixel micro-summaries for ONE specific `layer`
    /// intersecting `tile.physical_rect()`, skipping all other layers completely.
    pub fn query_tile_layer(&self, tile: TileKey, layer: u8) -> LayerTileQuery {
        let Some(layer_state) = self.layers.get(usize::from(layer)) else {
            return LayerTileQuery { layer, direct: Vec::new(), summaries: Vec::new(), summary_nodes_visited: 0 };
        };
        if layer_state.object_count == 0 {
            return LayerTileQuery { layer, direct: Vec::new(), summaries: Vec::new(), summary_nodes_visited: 0 };
        }
        let rect = tile.physical_rect();
        if !layer_state.visible_bounds.is_some_and(|lb| lb.intersects(&rect)) {
            return LayerTileQuery { layer, direct: Vec::new(), summaries: Vec::new(), summary_nodes_visited: 0 };
        }
        let tile_bit = floor_log2_u128(pixel_ticks(tile.lod).max(1) as u128);
        let cut_level = (tile_bit / 3).min(MAX_SUMMARY_LEVEL);
        let direct_min_bit = cut_level.saturating_mul(3);

        let mut seen = BTreeSet::new();
        let mut direct = Vec::new();
        layer_state.for_each_direct_bucket(rect, direct_min_bit, |bucket| {
            bucket.collect_intersecting(&rect, &mut seen, &mut direct);
            false
        });

        let mut summaries = Vec::new();
        let mut summary_nodes_visited = 0usize;
        if cut_level > 0 && !layer_state.summary_nodes.is_empty() && layer_state.has_subpixel_bounds_intersecting(cut_level, rect) {
            summary_nodes_visited = layer_state.query_summaries_for_rect(rect, cut_level, layer, &mut summaries);
        }

        LayerTileQuery { layer, direct, summaries, summary_nodes_visited }
    }

    /// Return `true` if `tile.physical_rect()` contains any visible direct object or sub-pixel
    /// summary on any layer whose bit is set in `layer_mask`.
    pub fn tile_intersects_layer_mask(&self, tile: TileKey, layer_mask: u8) -> bool {
        (self.tile_populated_layer_mask(tile) & layer_mask) != 0
    }

    /// Query all direct objects AND bounded sub-pixel per-layer micro-summaries intersecting `rect`
    /// at pixel pitch `pixel_pitch_ticks` (used by both world tiles and lifted-ceiling CPU exports).
    pub fn query_rect_at_pitch(&self, rect: WorldRect, pixel_pitch_ticks: i128) -> TileQuery {
        let tile_bit = floor_log2_u128(pixel_pitch_ticks.max(1) as u128);
        let cut_level = (tile_bit / 3).min(MAX_SUMMARY_LEVEL);
        let direct_min_bit = cut_level.saturating_mul(3);

        let mut seen = BTreeSet::new();
        let mut direct = Vec::new();
        let mut summaries = Vec::new();
        let mut summary_nodes_visited = 0usize;

        for (l, layer_state) in self.layers.iter().enumerate() {
            if layer_state.object_count == 0 || !layer_state.visible_bounds.is_some_and(|lb| lb.intersects(&rect)) {
                continue;
            }
            layer_state.for_each_direct_bucket(rect, direct_min_bit, |bucket| {
                bucket.collect_intersecting(&rect, &mut seen, &mut direct);
                false
            });
            if cut_level > 0 && !layer_state.summary_nodes.is_empty() && layer_state.has_subpixel_bounds_intersecting(cut_level, rect) {
                let visited = layer_state.query_summaries_for_rect(rect, cut_level, l as u8, &mut summaries);
                summary_nodes_visited = summary_nodes_visited.saturating_add(visited);
            }
        }

        TileQuery { direct, summaries, summary_nodes_visited }
    }

    /// Split a layer-0 summary cell's sub-pixel objects around `split_revs`.
    pub fn split_summary_epochs(&self, key: SummaryKey, split_revs: &[u64]) -> Vec<SummaryEpoch> {
        self.split_summary_epochs_for_layer(key, 0, split_revs)
    }

    /// Split a summary cell's sub-pixel objects on `layer` around `split_revs` when one
    /// or more direct objects on the SAME `layer` straddle `(epoch.min_rev, epoch.max_rev)`.
    pub fn split_summary_epochs_for_layer(&self, key: SummaryKey, layer: u8, split_revs: &[u64]) -> Vec<SummaryEpoch> {
        let Some(layer_state) = self.layers.get(usize::from(layer)) else {
            return Vec::new();
        };
        let mut objs = Vec::new();
        layer_state.collect_subtree_objects(key, layer, &mut objs, MAX_INTERLEAVED_EXPAND);
        objs.sort_unstable_by_key(|&(k, _)| k);
        let num_buckets = split_revs.len() + 1;
        let mut buckets: Vec<Vec<(ChronologicalKey, SceneObject)>> = vec![Vec::new(); num_buckets];
        for (ckey, obj) in objs {
            let b = split_revs.partition_point(|&s| s <= ckey.created_rev);
            if let Some(slot) = buckets.get_mut(b) {
                slot.push((ckey, obj));
            }
        }
        let mut out = Vec::new();
        for bucket in buckets {
            if bucket.is_empty() {
                continue;
            }
            let min_rev = bucket.first().map_or(0, |x| x.0.created_rev);
            let max_rev = bucket.last().map_or(0, |x| x.0.created_rev);
            let mut grid = [[0.0f32; 4]; 64];
            for &(_, obj) in &bucket {
                layer_state.splat_object_into_grid(&self.world, obj, key, &mut grid);
            }
            let cells: Vec<(u8, [f32; 4])> = grid.iter().enumerate().filter(|(_, px)| px[3] > 0.0).map(|(i, &px)| (i as u8, px)).collect();
            if !cells.is_empty() {
                out.push(SummaryEpoch { layer, min_rev, max_rev, object_count: bucket.len() as u32, cells });
            }
        }
        out
    }

    /// Query all visible media intersecting a viewport world rect (used for media frame discovery).
    pub fn query_world_rect_media(&self, rect: WorldRect) -> Vec<MediaId> {
        let mut out = Vec::new();
        for (&id, r) in self.visible_media.iter() {
            if r.intersects(&rect) {
                out.push(id);
            }
        }
        out
    }

    /// Query all visible raster patches intersecting a viewport world rect (used for patch blob discovery).
    pub fn query_world_rect_patches(&self, rect: WorldRect) -> Vec<PatchId> {
        let mut out = Vec::new();
        for (&id, r) in self.visible_patches.iter() {
            if r.intersects(&rect) {
                out.push(id);
            }
        }
        out
    }

    /// Compute a stable per-layer content fingerprint for one `(tile, layer)` tile (used to key
    /// the local per-layer disk cache `KLTIL01\0`).
    ///
    /// Direct items are sorted by [`ChronologicalKey`] so hash stability is immune to
    /// `direct_grid::swap_remove` order changes. Explicitly omits `hidden_layers`, `opacity`,
    /// `blend_mode`, `lock_alpha`, `locked`, `name`, `layer_order`, and all other layers `j != layer`.
    pub fn layer_tile_content_hash(&self, key: LayerTileKey, query: &LayerTileQuery) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"komaphone-layer-tile-v1:");
        h.update(self.world.canvas.as_str().as_bytes());
        h.update(&[key.layer, key.tile.lod]);
        h.update(&key.tile.tx.to_le_bytes());
        h.update(&key.tile.ty.to_le_bytes());
        h.update(&(TILE_LOGICAL).to_le_bytes());

        let mut direct_items: Vec<(ChronologicalKey, SceneObject, u64)> = Vec::with_capacity(query.direct.len());
        if let Some(layer_state) = self.layers.get(usize::from(key.layer)) {
            for &obj in &query.direct {
                if let Some(e) = layer_state.entries.get(&obj)
                    && e.visible
                    && e.layer == key.layer
                {
                    direct_items.push((ChronologicalKey::entry(e), obj, e.changed_rev));
                }
            }
        }
        direct_items.sort_unstable_by_key(|(ckey, _, _)| *ckey);
        for (ckey, obj, changed_rev) in direct_items {
            match obj {
                SceneObject::Stroke(id) => {
                    h.update(&[1u8]);
                    h.update(id.as_str().as_bytes());
                }
                SceneObject::Media(id) => {
                    h.update(&[2u8]);
                    h.update(id.as_str().as_bytes());
                }
                SceneObject::Patch(id) => {
                    h.update(&[4u8]);
                    h.update(id.as_str().as_bytes());
                }
            }
            h.update(&ckey.created_rev.to_le_bytes());
            h.update(&changed_rev.to_le_bytes());
        }

        let mut summary_indices: Vec<usize> = (0..query.summaries.len()).collect();
        summary_indices.sort_unstable_by_key(|&i| query.summaries.get(i).map(|(sk, ep)| (*sk, ep.min_rev, ep.max_rev)));
        for i in summary_indices {
            if let Some((skey, epoch)) = query.summaries.get(i)
                && epoch.layer == key.layer
            {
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
        }
        *h.finalize().as_bytes()
    }
}

fn build_stroke_entry(id: StrokeId, shared: &SharedStroke) -> Result<IndexedEntry> {
    let layer = validate_layer(shared.stroke.layer)?;
    let (rect, polyline_chunks) = build_stroke_rect_and_chunks(&shared.stroke)?;
    let extent_bit = floor_log2_u128(rect.max_extent_ticks());
    let leaf_level = (extent_bit / 3).min(MAX_SUMMARY_LEVEL);
    Ok(IndexedEntry {
        object: SceneObject::Stroke(id),
        layer,
        rect,
        device: shared.device,
        created_rev: shared.created_revision,
        changed_rev: shared.changed_revision,
        extent_bit,
        leaf_level,
        visible: shared.visible,
        polyline_chunks,
    })
}

fn build_media_entry(id: MediaId, shared: &SharedMedia) -> Result<IndexedEntry> {
    let layer = validate_layer(shared.media.layer)?;
    let rect = media_world_rect(&shared.media).map_err(|e| err(e.to_string()))?;
    let extent_bit = floor_log2_u128(rect.max_extent_ticks());
    let leaf_level = (extent_bit / 3).min(MAX_SUMMARY_LEVEL);
    Ok(IndexedEntry {
        object: SceneObject::Media(id),
        layer,
        rect,
        device: shared.device,
        created_rev: shared.created_revision,
        changed_rev: shared.changed_revision,
        extent_bit,
        leaf_level,
        visible: shared.visible,
        polyline_chunks: None,
    })
}

fn build_patch_entry(id: PatchId, shared: &SharedPatch) -> Result<IndexedEntry> {
    let layer = validate_layer(shared.patch.layer)?;
    let rect = patch_world_rect(&shared.patch).map_err(|e| err(e.to_string()))?;
    let extent_bit = floor_log2_u128(rect.max_extent_ticks());
    let leaf_level = (extent_bit / 3).min(MAX_SUMMARY_LEVEL);
    Ok(IndexedEntry {
        object: SceneObject::Patch(id),
        layer,
        rect,
        device: shared.device,
        created_rev: shared.created_revision,
        changed_rev: shared.changed_revision,
        extent_bit,
        leaf_level,
        visible: shared.visible,
        polyline_chunks: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_scene::shared::{OpId, WorldOp};
    use photocraft_scene::spatial::select_target_lod;
    use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, Viewport, coordinates};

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
    fn append_stroke(world: &mut WorldState, writer: u128, stroke: Stroke) {
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(writer)).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(10_000 + u128::from(rev))).unwrap(),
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
    fn chronological_key_total_order_and_cross_device_summary_split() {
        let mut world = WorldState::new(cid(), owner(0), "Split Index".into()).unwrap();
        // Rev 1 (dev 2): tiny depth-1 red mark at (32, 32).
        append_stroke(
            &mut world,
            2,
            Stroke {
                id: StrokeId::new(&hex(1)).unwrap(),
                canvas: cid(),
                owner: owner(2),
                revision: 0,
                layer: 0,
                anchor: RegionKey { depth: 1, ..Default::default() },
                points: vec![[3200.0, 3200.0], [3204.0, 3200.0]],
                width: 4.0,
                color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                preserve_alpha: false,
            },
        );
        // Rev 2 (dev 1 < dev 2): coarse depth-0 eraser over (32, 32), straddling dev 2's tiny marks!
        append_stroke(
            &mut world,
            1,
            Stroke {
                id: StrokeId::new(&hex(2)).unwrap(),
                canvas: cid(),
                owner: owner(1),
                revision: 0,
                layer: 0,
                anchor: RegionKey { depth: 0, ..Default::default() },
                points: vec![[32.0, 32.0]],
                width: 48.0,
                color: Srgba { rgba: [0.0, 0.0, 0.0, 1.0] },
                erase: true,
                brush: None,
                samples: None,
                preserve_alpha: false,
            },
        );
        // Rev 3 (dev 2): tiny depth-1 blue mark at (32, 32).
        append_stroke(
            &mut world,
            2,
            Stroke {
                id: StrokeId::new(&hex(3)).unwrap(),
                canvas: cid(),
                owner: owner(2),
                revision: 0,
                layer: 0,
                anchor: RegionKey { depth: 1, ..Default::default() },
                points: vec![[3200.0, 3200.0], [3204.0, 3200.0]],
                width: 4.0,
                color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                preserve_alpha: false,
            },
        );

        let index = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let q = index.query_tile(TileKey::new(lod, 0, 0).unwrap());
        assert_eq!(q.summaries.len(), 1, "single shared-paper summary node");
        let (skey, epoch) = &q.summaries[0];
        assert_eq!(epoch.layer, 0);
        assert_eq!((epoch.min_rev, epoch.max_rev), (1, 3));
        // Splitting around dev 1's rev-2 direct eraser yields two sub-epochs: [rev 1..1] and [rev 3..3].
        let sub = index.split_summary_epochs(*skey, &[2]);
        assert_eq!(sub.len(), 2);
        assert_eq!((sub[0].min_rev, sub[0].max_rev), (1, 1));
        assert_eq!((sub[1].min_rev, sub[1].max_rev), (3, 3));

        // ChronologicalKey orders strictly by created_rev, then kind_rank, then device, then object_id.
        let k_sum0 = ChronologicalKey::summary(1, *skey);
        let k_erase = ChronologicalKey::stroke(2, dev(1), StrokeId::new(&hex(2)).unwrap());
        let k_sum1 = ChronologicalKey::summary(3, *skey);
        let k_patch = ChronologicalKey::patch(3, dev(1), PatchId::new(&hex(8)).unwrap());
        let k_prev_lo = ChronologicalKey::preview(4, dev(1), StrokeId::new(&hex(10)).unwrap());
        let k_prev_hi = ChronologicalKey::preview(4, dev(2), StrokeId::new(&hex(9)).unwrap());
        assert!(k_sum0 < k_erase);
        assert!(k_erase < k_sum1);
        assert!(k_sum1 < k_patch);
        assert!(k_patch < k_prev_lo);
        assert!(k_prev_lo < k_prev_hi);
    }

    #[test]
    fn sparse_per_layer_summaries_allocate_only_populated_layers_and_isolate_revisions() {
        let mut world = WorldState::new(cid(), owner(0), "Sparse Layers".into()).unwrap();
        // Tiny depth-1 red mark on layer 0, tiny depth-1 blue mark on layer 5.
        append_stroke(
            &mut world,
            1,
            Stroke {
                id: StrokeId::new(&hex(1)).unwrap(),
                canvas: cid(),
                owner: owner(1),
                revision: 0,
                layer: 0,
                anchor: RegionKey { depth: 1, ..Default::default() },
                points: vec![[3200.0, 3200.0], [3204.0, 3200.0]],
                width: 4.0,
                color: Srgba { rgba: [1.0, 0.0, 0.0, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                preserve_alpha: false,
            },
        );
        append_stroke(
            &mut world,
            2,
            Stroke {
                id: StrokeId::new(&hex(2)).unwrap(),
                canvas: cid(),
                owner: owner(2),
                revision: 0,
                layer: 5,
                anchor: RegionKey { depth: 1, ..Default::default() },
                points: vec![[3200.0, 3200.0], [3204.0, 3200.0]],
                width: 4.0,
                color: Srgba { rgba: [0.0, 0.0, 1.0, 1.0] },
                erase: false,
                brush: None,
                samples: None,
                preserve_alpha: false,
            },
        );

        let index = WorldSceneIndex::new(&world).unwrap();
        let view = Viewport { camera: coordinates::home(cid()), width: 256, height: 256 };
        let lod = select_target_lod(&view, 1.0, 144, None).unwrap();
        let q = index.query_tile(TileKey::new(lod, 0, 0).unwrap());
        let layers: Vec<u8> = q.summaries.iter().map(|(_, ep)| ep.layer).collect();
        assert_eq!(layers, vec![0, 5], "only populated layers 0 and 5 should emit summary epochs");
        // Verify sparse per-layer summary maps: layers 1..=4, 6, 7 stay completely empty!
        for empty_layer in [1usize, 2, 3, 4, 6, 7] {
            assert!(index.layers[empty_layer].summary_nodes.is_empty(), "unpopulated layer {empty_layer} must stay empty");
        }
    }

    #[test]
    fn per_layer_direct_grid_bounds_and_queries_stay_exact_across_add_undo_redo_and_reconcile() {
        use photocraft_scene::shared::media::{AssetHash, Credit, MediaFrame, MediaSource, Provenance};
        use photocraft_scene::shared::{MediaPlacement, PatchKind, RasterPatch, SourceId};

        let make_stroke = |id: u128, layer: u8, x0: f64, y0: f64, x1: f64, y1: f64| Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(1),
            revision: 0,
            layer,
            anchor: RegionKey::default(),
            points: vec![[x0, y0], [x1, y1]],
            width: 12.0,
            color: Srgba { rgba: [0.9, 0.2, 0.1, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        let apply_edit_both = |world: &mut WorldState, idx: &mut WorldSceneIndex, writer: u128, action: Edit| {
            let rev = world.revision + 1;
            let seq = world.next_sequence(dev(writer)).unwrap();
            let ev = AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(50_000 + u128::from(rev))).unwrap(),
                    canvas: world.canvas,
                    author: owner(writer),
                    device: dev(writer),
                    sequence: seq,
                    authority_epoch: 1,
                    action,
                },
            };
            world.apply(&ev).unwrap();
            idx.apply_accepted(&ev).unwrap()
        };

        let mut world = WorldState::new(cid(), owner(0), "PerLayerDirectGrid".into()).unwrap();
        let mut idx = WorldSceneIndex::new(&world).unwrap();

        let s_l0_a = make_stroke(101, 0, 40.0, 40.0, 90.0, 40.0);
        let s_l0_b = make_stroke(102, 0, 600.0, 600.0, 660.0, 600.0);
        let s_l2 = make_stroke(103, 2, 300.0, 100.0, 340.0, 100.0);
        let s_l0_a_id = s_l0_a.id;
        let s_l0_b_id = s_l0_b.id;
        let s_l2_id = s_l2.id;

        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::AddStroke { stroke: s_l0_a });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::AddStroke { stroke: s_l0_b });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::AddStroke { stroke: s_l2 });

        let m_hash = AssetHash::new(&"a".repeat(64)).unwrap();
        let m_id = MediaId::new(&hex(201)).unwrap();
        let media = MediaPlacement {
            id: m_id,
            canvas: cid(),
            owner: owner(1),
            anchor: RegionKey::default(),
            offset: [100.0, 100.0],
            width: 40.0,
            height: 40.0,
            looping: false,
            layer: 3,
            preserve_alpha: false,
            frames: vec![MediaFrame { hash: m_hash, byte_len: 16, width: 16, height: 16, duration_ms: 100 }],
            provenance: Provenance {
                source: MediaSource::Gallery { entry: SourceId::new(&hex(202)).unwrap(), room: None, game: None, chain: 0, frame: None },
                source_revision: 1,
                artifact_hash: m_hash,
                authors: vec![Credit { profile: owner(1), label: "T".into() }],
            },
        };
        let p_id = PatchId::new(&hex(301)).unwrap();
        let patch = RasterPatch {
            id: p_id,
            canvas: cid(),
            owner: owner(1),
            layer: 4,
            preserve_alpha: false,
            anchor: RegionKey::default(),
            offset: [300.0, 300.0],
            width: 48.0,
            height: 48.0,
            pixel_w: 16,
            pixel_h: 16,
            kind: PatchKind::Fill { color: Srgba { rgba: [0.2, 0.7, 0.3, 1.0] }, mask_asset: m_hash, mask_byte_len: 16 },
        };
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::PlaceMedia { media: Box::new(media) });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::AddPatch { patch: Box::new(patch) });

        let t00 = TileKey::new(94, 0, 0).unwrap();
        let t10 = TileKey::new(94, 1, 0).unwrap();
        let t11 = TileKey::new(94, 1, 1).unwrap();
        let t22 = TileKey::new(94, 2, 2).unwrap();
        let t_far = TileKey::new(94, 10, 10).unwrap();

        // Layer isolation & out-of-bounds checks.
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t00, 0)));
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t22, 0)));
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(t10, 0)));
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(t_far, 0)));
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t10, 2)));
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(t00, 2)));
        assert_eq!(idx.query_tile_layer(t00, 0).direct, vec![SceneObject::Stroke(s_l0_a_id)]);
        assert_eq!(idx.query_tile_layer(t10, 2).direct, vec![SceneObject::Stroke(s_l2_id)]);
        assert!(idx.query_tile_layer(t_far, 0).is_empty());
        assert_eq!(idx.query_world_rect_media(t00.physical_rect()), vec![m_id]);
        assert!(idx.query_world_rect_media(t22.physical_rect()).is_empty());
        assert_eq!(idx.query_world_rect_patches(t11.physical_rect()), vec![p_id]);
        assert!(idx.query_world_rect_patches(t00.physical_rect()).is_empty());

        // Hide boundary stroke on L0 -> bounds shrink tightly to `s_l0_a` and `t22` becomes empty!
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetStrokeVisible { stroke: s_l0_b_id, visible: false });
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t00, 0)));
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(t22, 0)));
        assert_eq!(idx.layers[0].visible_bounds, idx.entry(SceneObject::Stroke(s_l0_a_id)).map(|e| e.rect));

        // Hide last stroke on L2, media on L3, patch on L4 -> layer bounds clear to None and queries empty.
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetStrokeVisible { stroke: s_l2_id, visible: false });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetMediaVisible { media: m_id, visible: false });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetPatchVisible { patch: p_id, visible: false });
        assert!(idx.layers[2].visible_bounds.is_none());
        assert!(idx.layers[2].direct_grid.is_empty());
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(t10, 2)));
        assert!(idx.query_world_rect_media(t00.physical_rect()).is_empty());
        assert!(idx.query_world_rect_patches(t11.physical_rect()).is_empty());

        // Redo restores bounds, grid buckets, and media/patch lookup cleanly.
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetStrokeVisible { stroke: s_l0_b_id, visible: true });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetStrokeVisible { stroke: s_l2_id, visible: true });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetMediaVisible { media: m_id, visible: true });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetPatchVisible { patch: p_id, visible: true });
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t22, 0)));
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t10, 2)));
        assert_eq!(idx.query_world_rect_media(t00.physical_rect()), vec![m_id]);
        assert_eq!(idx.query_world_rect_patches(t11.physical_rect()), vec![p_id]);
    }

    #[test]
    fn per_layer_direct_grid_reconcile_diverged_matches_fresh_build() {
        let make_stroke = |id: u128, author: u128, layer: u8, x0: f64, y0: f64, x1: f64, y1: f64| Stroke {
            id: StrokeId::new(&hex(id)).unwrap(),
            canvas: cid(),
            owner: owner(author),
            revision: 0,
            layer,
            anchor: RegionKey::default(),
            points: vec![[x0, y0], [x1, y1]],
            width: 12.0,
            color: Srgba { rgba: [0.9, 0.2, 0.1, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        let mut world = WorldState::new(cid(), owner(0), "PerLayerReconcile".into()).unwrap();
        append_stroke(&mut world, 1, make_stroke(101, 1, 0, 40.0, 40.0, 90.0, 40.0));
        append_stroke(&mut world, 1, make_stroke(102, 1, 2, 300.0, 100.0, 340.0, 100.0));
        let mut idx = WorldSceneIndex::new(&world).unwrap();

        let mut target = world.clone();
        let opt_rev = world.revision + 1;
        let opt_seq = world.next_sequence(dev(1)).unwrap();
        let opt_ev = AcceptedOp {
            revision: opt_rev,
            op: WorldOp {
                id: OpId::new(&hex(99_000)).unwrap(),
                canvas: world.canvas,
                author: owner(1),
                device: dev(1),
                sequence: opt_seq,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: make_stroke(104, 1, 5, 800.0, 800.0, 860.0, 800.0) },
            },
        };
        world.apply(&opt_ev).unwrap();
        let _ = idx.apply_accepted(&opt_ev).unwrap();
        let t33 = TileKey::new(94, 3, 3).unwrap();
        assert!(idx.layer_tile_has_content(LayerTileKey::new(t33, 5)));

        let peer_rev = target.revision + 1;
        let peer_seq = target.next_sequence(dev(2)).unwrap();
        target
            .apply(&AcceptedOp {
                revision: peer_rev,
                op: WorldOp {
                    id: OpId::new(&hex(99_001)).unwrap(),
                    canvas: target.canvas,
                    author: owner(2),
                    device: dev(2),
                    sequence: peer_seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: make_stroke(105, 2, 6, 40.0, 300.0, 90.0, 300.0) },
                },
            })
            .unwrap();
        let rec_delta = idx.reconcile_diverged(&target).unwrap().expect("in-place reconcile expected");
        assert!(rec_delta.affects_layer(5) && rec_delta.affects_layer(6));
        let fresh = WorldSceneIndex::new(&target).unwrap();
        assert_eq!(idx.indexed_references(), fresh.indexed_references());
        for l in 0..LAYER_COUNT {
            assert_eq!(idx.layers[l].visible_bounds, fresh.layers[l].visible_bounds);
            assert_eq!(idx.layers[l].leaf_level_bounds, fresh.layers[l].leaf_level_bounds);
        }
        assert_eq!(idx.visible_media, fresh.visible_media);
        assert_eq!(idx.visible_patches, fresh.visible_patches);
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(t33, 5)));
        assert!(idx.layer_tile_has_content(LayerTileKey::new(TileKey::new(94, 0, 1).unwrap(), 6)));
    }

    #[test]
    fn ew24_05_layer_rect_has_content_short_circuits_outside_summary_bounds() {
        let mut world = WorldState::new(cid(), owner(0), "EW24-05-SummaryBounds".into()).unwrap();
        // Large depth-0 stroke spanning [-5000, +5000] on Layer 0 (so layer_visible_bounds[0] is huge).
        let wide_stroke = Stroke {
            id: StrokeId::new(&hex(50_001)).unwrap(),
            canvas: cid(),
            owner: owner(1),
            revision: 0,
            layer: 0,
            anchor: RegionKey::default(),
            points: vec![[-5000.0, 0.0], [5000.0, 0.0]],
            width: 12.0,
            color: Srgba { rgba: [0.2, 0.2, 0.8, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        append_stroke(&mut world, 1, wide_stroke);

        // Deep-zoom sub-pixel spiral stroke localized near origin at depth 6 on Layer 0.
        let deep_stroke_id = StrokeId::new(&hex(50_002)).unwrap();
        let deep_stroke = Stroke {
            id: deep_stroke_id,
            canvas: cid(),
            owner: owner(1),
            revision: 0,
            layer: 0,
            anchor: RegionKey { depth: 6, x: photocraft_scene::Wide(0), y: photocraft_scene::Wide(0) },
            points: vec![[0.0, 0.0], [20.0, 20.0]],
            width: 4.0,
            color: Srgba { rgba: [0.9, 0.1, 0.1, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        append_stroke(&mut world, 1, deep_stroke);

        let mut idx = WorldSceneIndex::new(&world).unwrap();

        // Tile (0, 0) at LOD 94 contains the deep spiral -> MUST still visit summary_nodes and report content!
        let spiral_tile = TileKey::new(94, 0, 0).unwrap();
        let spiral_query = idx.query_tile_layer(spiral_tile, 0);
        assert!(spiral_query.summary_nodes_visited > 0, "tile containing deep spiral must still walk summary_nodes");
        assert!(!spiral_query.summaries.is_empty(), "tile containing deep spiral must emit sub-pixel summaries");

        // Empty tile INSIDE layer_visible_bounds[0] X-span (tx = 5, ty = 5, far off y=0 line) but OUTSIDE the deep spiral:
        // must skip summary_nodes BFS in O(1) (`summary_nodes_visited == 0`)!
        let empty_inside_layer_bounds = TileKey::new(94, 5, 5).unwrap();
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(empty_inside_layer_bounds, 0)));
        let empty_query = idx.query_tile_layer(empty_inside_layer_bounds, 0);
        assert!(empty_query.is_empty());
        assert_eq!(empty_query.summary_nodes_visited, 0, "empty tile outside deep spiral must skip summary_nodes BFS");

        // Tile completely outside layer_visible_bounds[0] must also short-circuit with 0 summary_nodes visited.
        let far_outside = TileKey::new(94, 500, 500).unwrap();
        assert!(!idx.layer_tile_has_content(LayerTileKey::new(far_outside, 0)));
        let far_query = idx.query_tile_layer(far_outside, 0);
        assert!(far_query.is_empty());
        assert_eq!(far_query.summary_nodes_visited, 0);

        // Undoing the deep spiral must clear its leaf-level bounds and keep incremental index equal to fresh build.
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(1)).unwrap();
        let undo_ev = AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(50_099)).unwrap(),
                canvas: world.canvas,
                author: owner(1),
                device: dev(1),
                sequence: seq,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: deep_stroke_id, visible: false },
            },
        };
        world.apply(&undo_ev).unwrap();
        let _ = idx.apply_accepted(&undo_ev).unwrap();
        let fresh = WorldSceneIndex::new(&world).unwrap();
        for l in 0..LAYER_COUNT {
            assert_eq!(idx.layers[l].leaf_level_bounds, fresh.layers[l].leaf_level_bounds);
        }
        let after_undo_query = idx.query_tile_layer(spiral_tile, 0);
        assert_eq!(after_undo_query.summary_nodes_visited, 0, "after undoing sole deep spiral, summary BFS must be skipped");
    }

    #[test]
    fn ew24_07_layer_rect_has_any_object_detects_subpixel_objects_and_skips_empty_regions() {
        let mut world = WorldState::new(cid(), owner(0), "EW24-07-AnyObj".into()).unwrap();
        // Put a tiny depth-6 sub-pixel stroke at origin on Layer 1.
        let deep_stroke_id = StrokeId::new(&hex(50_011)).unwrap();
        let deep_stroke = Stroke {
            id: deep_stroke_id,
            canvas: cid(),
            owner: owner(1),
            revision: 0,
            layer: 1,
            anchor: RegionKey { depth: 6, x: photocraft_scene::Wide(0), y: photocraft_scene::Wide(0) },
            points: vec![[0.0, 0.0], [10.0, 10.0]],
            width: 4.0,
            color: Srgba { rgba: [0.1, 0.8, 0.2, 1.0] },
            erase: false,
            brush: None,
            samples: None,
            preserve_alpha: false,
        };
        append_stroke(&mut world, 1, deep_stroke);

        let mut idx = WorldSceneIndex::new(&world).unwrap();
        let origin_tile_rect = TileKey::new(94, 0, 0).unwrap().logical_rect();
        let empty_region_rect = TileKey::new(94, 10, 10).unwrap().logical_rect();

        // Layer 1 has the tiny depth-6 sub-pixel stroke inside origin_tile_rect (even though it's sub-pixel at LOD 94!).
        assert!(idx.layer_rect_has_any_object(1, origin_tile_rect), "must detect sub-pixel depth-6 stroke inside coarse rect");
        assert!(!idx.layer_rect_has_any_object(1, empty_region_rect), "must skip empty region on populated layer");
        assert!(!idx.layer_rect_has_any_object(0, origin_tile_rect), "must remain strictly layer-isolated");
        assert!(!idx.layer_rect_has_any_object(99, origin_tile_rect), "out-of-bounds layer must return false without panic");

        // Hiding/undoing the stroke clears detection cleanly.
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev(1)).unwrap();
        let undo_ev = AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(50_100)).unwrap(),
                canvas: world.canvas,
                author: owner(1),
                device: dev(1),
                sequence: seq,
                authority_epoch: 1,
                action: Edit::SetStrokeVisible { stroke: deep_stroke_id, visible: false },
            },
        };
        world.apply(&undo_ev).unwrap();
        let _ = idx.apply_accepted(&undo_ev).unwrap();
        assert!(!idx.layer_rect_has_any_object(1, origin_tile_rect), "hidden/undone stroke must no longer be detected");
    }
}
