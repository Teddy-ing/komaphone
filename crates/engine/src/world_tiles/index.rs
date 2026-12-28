//! Octave-bucketed world spatial index and bounded sparse `8×8` per-layer micro-summary tree.
//!
//! Eliminates the legacy `MAX_VISIBLE_STROKES = 4,096` depth-0 overview ceiling and
//! supports O(1) incremental event apply/undo (powering live edits and catch-up
//! playback) while preserving exact per-layer chronological shared-paper ordering
//! across all 8 layers between direct objects (strokes, media, raster patches) and
//! sub-pixel deep summaries.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use photocraft_scene::shared::{
    AcceptedOp, DeviceId, Edit, MAX_EVENT_PAGE, MediaId, PatchId, PatchKind, SharedMedia, SharedPatch, SharedStroke, WorldLayer, WorldState,
};
use photocraft_scene::spatial::{TILE_LOGICAL, TileKey, WorldRect, media_world_rect, patch_world_rect, pixel_ticks, stroke_world_rect};
use photocraft_scene::{LAYER_COUNT, StrokeId};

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
/// Number of tracked extent octaves (`0..=119`).
const EXTENT_BIT_COUNT: usize = 120;
/// Number of summary levels (`0..=MAX_SUMMARY_LEVEL`).
const SUMMARY_LEVEL_COUNT: usize = MAX_SUMMARY_LEVEL as usize + 1;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SceneObject {
    Stroke(StrokeId),
    Media(MediaId),
    Patch(PatchId),
}

#[derive(Clone, Copy, Debug)]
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
            for c in 0..4 {
                sum[c] += px[c];
            }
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
    leaves: BTreeSet<SceneObject>,
    /// Bit `sy * 8 + sx` is set iff child `(level - 1, cx*8+sx, cy*8+sy)` has a non-empty slot for this layer.
    child_mask: u64,
    /// Cached `8×8` summary of ONLY the strictly deeper subtree (`level - 1` children) on this layer.
    children_summary: Option<SummaryEpoch>,
    /// Cached 1-pixel total average of `children_summary` + `leaves` on this layer,
    /// fed upward into `parent.layers[L].children_summary`.
    total_pixel: Option<(u64, u64, u32, [f32; 4])>,
}

#[derive(Clone, Default)]
struct SummaryNode {
    /// Sparse per-layer `8×8` summary slots: allocated ONLY for populated layers (`0..8`).
    layers: [Option<Box<LayerSummarySlot>>; LAYER_COUNT],
}

impl SummaryNode {
    fn slot(&self, layer: u8) -> Option<&LayerSummarySlot> {
        self.layers.get(usize::from(layer)).and_then(Option::as_deref)
    }

    fn slot_mut(&mut self, layer: u8) -> Option<&mut LayerSummarySlot> {
        self.layers.get_mut(usize::from(layer)).and_then(Option::as_deref_mut)
    }

    fn ensure_slot(&mut self, layer: u8) -> Option<&mut LayerSummarySlot> {
        let entry = self.layers.get_mut(usize::from(layer))?;
        Some(entry.get_or_insert_with(|| Box::new(LayerSummarySlot::default())))
    }

    fn union_child_mask(&self) -> u64 {
        let mut mask = 0u64;
        for slot in self.layers.iter().flatten() {
            mask |= slot.child_mask;
        }
        mask
    }

    fn is_empty(&self) -> bool {
        self.layers.iter().all(Option::is_none)
    }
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

/// Per-layer direct spatial grid cell storing Structure-of-Arrays `(rects, objects)` inline
/// plus an exact union bounding box for O(1) out-of-bounds rejection without `entries` lookups.
#[derive(Clone)]
struct DirectBucket {
    bounds: WorldRect,
    rects: Vec<WorldRect>,
    objects: Vec<SceneObject>,
}

impl DirectBucket {
    fn new(obj: SceneObject, rect: WorldRect) -> Self {
        Self { bounds: rect, rects: vec![rect], objects: vec![obj] }
    }

    fn push(&mut self, obj: SceneObject, rect: WorldRect) {
        self.bounds = self.bounds.union(&rect);
        self.rects.push(rect);
        self.objects.push(obj);
    }

    fn remove(&mut self, obj: SceneObject) -> Option<WorldRect> {
        let pos = self.objects.iter().position(|o| *o == obj)?;
        self.objects.swap_remove(pos);
        let removed_rect = self.rects.swap_remove(pos);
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

/// Immutable-friendly world scene index with O(1) incremental updates and
/// bounded sparse per-layer micro-summaries for cold-cache deep-zoom overviews.
#[derive(Clone)]
pub struct WorldSceneIndex {
    world: WorldState,
    entries: BTreeMap<SceneObject, IndexedEntry>,
    /// Per-layer octave-bucketed direct spatial grid: `direct_grid[layer][(extent_bit, gy, gx)] -> bucket`.
    direct_grid: [BTreeMap<(u8, i128, i128), DirectBucket>; LAYER_COUNT],
    /// Exact union world bounds of all currently visible objects on each layer (`0..LAYER_COUNT`).
    layer_visible_bounds: [Option<WorldRect>; LAYER_COUNT],
    /// Exact union world bounds of currently visible objects per `(layer, leaf_level)` (`0..=MAX_SUMMARY_LEVEL`)
    /// so empty tiles outside localized deep-zoom clusters skip `summary_nodes` BFS in O(1) (`EW24-05`).
    layer_leaf_level_bounds: Box<[[Option<WorldRect>; SUMMARY_LEVEL_COUNT]; LAYER_COUNT]>,
    /// Sparse map of currently visible media items for O(#media) viewport discovery.
    visible_media: BTreeMap<MediaId, WorldRect>,
    /// Sparse map of currently visible raster patches for O(#patches) viewport discovery.
    visible_patches: BTreeMap<PatchId, WorldRect>,
    /// Exact count of visible indexed objects per layer (`0..LAYER_COUNT`).
    layer_object_counts: [usize; LAYER_COUNT],
    /// Exact count of visible indexed objects per `(layer, extent_bit)` so bits clear cleanly on undo.
    layer_bit_counts: [[u32; EXTENT_BIT_COUNT]; LAYER_COUNT],
    /// Per-layer populated extent-bit mask: bit `b` set iff `layer_bit_counts[L][b] > 0`.
    layer_populated_bits: [u128; LAYER_COUNT],
    /// Union populated extent-bit mask across all layers.
    populated_bits: u128,
    /// Sparse `8×8` per-layer micro-summary tree across levels `0..=MAX_SUMMARY_LEVEL`.
    summary_nodes: BTreeMap<SummaryKey, SummaryNode>,
    /// Dirty summary nodes pending bottom-up refresh: `key -> dirty layer bitmask`.
    dirty_summary: BTreeMap<SummaryKey, u8>,
    total_references: usize,
}

impl WorldSceneIndex {
    pub fn new(world: &WorldState) -> Result<Self> {
        world.validate().map_err(|e| err(e.to_string()))?;
        let mut idx = Self {
            world: world.clone(),
            entries: BTreeMap::new(),
            direct_grid: std::array::from_fn(|_| BTreeMap::new()),
            layer_visible_bounds: [None; LAYER_COUNT],
            layer_leaf_level_bounds: Box::new([[None; SUMMARY_LEVEL_COUNT]; LAYER_COUNT]),
            visible_media: BTreeMap::new(),
            visible_patches: BTreeMap::new(),
            layer_object_counts: [0; LAYER_COUNT],
            layer_bit_counts: [[0; EXTENT_BIT_COUNT]; LAYER_COUNT],
            layer_populated_bits: [0; LAYER_COUNT],
            populated_bits: 0,
            summary_nodes: BTreeMap::new(),
            dirty_summary: BTreeMap::new(),
            total_references: 0,
        };
        for (&id, shared) in &world.strokes {
            idx.index_stroke(id, shared)?;
        }
        for (&id, shared) in &world.media {
            idx.index_media(id, shared)?;
        }
        for (&id, shared) in &world.patches {
            idx.index_patch(id, shared)?;
        }
        idx.rebuild_dirty_summaries();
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

    /// Exact count of currently visible indexed objects (strokes, media, patches) on `layer`.
    pub fn layer_object_count(&self, layer: u8) -> usize {
        self.layer_object_counts.get(usize::from(layer)).copied().unwrap_or(0)
    }

    /// Bitmask of layers that currently contain at least one visible indexed object anywhere on the canvas.
    pub fn populated_layer_mask(&self) -> u8 {
        let mut mask = 0u8;
        for (l, &cnt) in self.layer_object_counts.iter().enumerate() {
            if cnt > 0 {
                mask |= 1u8 << l;
            }
        }
        mask
    }

    pub fn indexed_references(&self) -> usize {
        self.total_references
    }

    pub fn entry(&self, obj: SceneObject) -> Option<&IndexedEntry> {
        self.entries.get(&obj)
    }

    /// Bounded lookup of any visible indexed objects intersecting `rect` regardless of
    /// scale/pitch (including sub-pixel deep-zoom objects summarized at overview scale).
    pub fn query_rect_any(&self, rect: WorldRect, limit: usize) -> Vec<SceneObject> {
        let mut out = Vec::new();
        for (&obj, entry) in &self.entries {
            if out.len() >= limit {
                break;
            }
            if entry.visible && entry.rect.intersects(&rect) {
                out.push(obj);
            }
        }
        out
    }

    /// Incrementally apply one `AcceptedOp` in O(1), updating direct cells and
    /// dirtying only `<= 33` summary ancestor cells on the affected layer.
    /// Returns per-layer dirty delta; `Edit::UpdateLayer` and `Edit::ReorderLayers`
    /// emit an empty [`SceneDirtyDelta`] (zero tile invalidations).
    pub fn apply_accepted(&mut self, event: &AcceptedOp) -> Result<SceneDirtyDelta> {
        let dirty = self.apply_accepted_deferred(event)?;
        if !self.dirty_summary.is_empty() {
            self.rebuild_dirty_summaries();
        }
        Ok(dirty)
    }

    fn apply_accepted_deferred(&mut self, event: &AcceptedOp) -> Result<SceneDirtyDelta> {
        self.world.apply(event).map_err(|e| err(e.to_string()))?;
        let mut delta = SceneDirtyDelta::default();
        match &event.op.action {
            Edit::AddStroke { stroke } | Edit::CopyStroke { stroke, .. } => {
                if let Some(shared) = self.world.strokes.get(&stroke.id).cloned() {
                    let (layer, rect, visible) = self.index_stroke(stroke.id, &shared)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Edit::SetStrokeVisible { stroke, visible } => {
                if let Some((layer, rect)) = self.set_object_visible(SceneObject::Stroke(*stroke), *visible, event.revision) {
                    delta.push_rect(layer, rect);
                }
            }
            Edit::PlaceMedia { media } => {
                if let Some(shared) = self.world.media.get(&media.id).cloned() {
                    let (layer, rect, visible) = self.index_media(media.id, &shared)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Edit::SetMediaVisible { media, visible } => {
                if let Some((layer, rect)) = self.set_object_visible(SceneObject::Media(*media), *visible, event.revision) {
                    delta.push_rect(layer, rect);
                }
            }
            Edit::AddPatch { patch } => {
                if let Some(shared) = self.world.patches.get(&patch.id).cloned() {
                    let (layer, rect, visible) = self.index_patch(patch.id, &shared)?;
                    if visible {
                        delta.push_rect(layer, rect);
                    }
                }
            }
            Edit::SetPatchVisible { patch, visible } => {
                if let Some((layer, rect)) = self.set_object_visible(SceneObject::Patch(*patch), *visible, event.revision) {
                    delta.push_rect(layer, rect);
                }
            }
            // Per-layer GPU/CPU compositing applies opacity, blend mode, lock_alpha, and layer_order
            // at composite time: zero tile invalidation and zero CPU rasterizations!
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
            let res: Result<()> = (|| {
                while self.world.revision < target_rev {
                    let remaining = target_rev - self.world.revision;
                    let step = usize::try_from(remaining.min(MAX_EVENT_PAGE as u64)).unwrap_or(MAX_EVENT_PAGE);
                    let slice = canonical.events_after(self.world.revision, step).map_err(|e| err(e.to_string()))?;
                    if slice.is_empty() {
                        return Err(err("Review history missing expected events"));
                    }
                    for event in slice {
                        let ev_delta = self.apply_accepted_deferred(event)?;
                        delta.merge(ev_delta);
                    }
                }
                Ok(())
            })();
            if !self.dirty_summary.is_empty() {
                self.rebuild_dirty_summaries();
            }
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
        let prev_rev = self.world.revision;
        let replayed = canonical.replay_to(target_rev).map_err(|e| err(e.to_string()))?;
        let mut touched_strokes = BTreeSet::new();
        let mut touched_media = BTreeSet::new();
        let mut touched_patches = BTreeSet::new();
        let mut cursor = target_rev;
        while cursor < prev_rev {
            let step = usize::try_from((prev_rev - cursor).min(MAX_EVENT_PAGE as u64)).unwrap_or(MAX_EVENT_PAGE);
            let undone = canonical.events_after(cursor, step).map_err(|e| err(e.to_string()))?;
            if undone.is_empty() {
                return Err(err("Review rewind history missing expected events"));
            }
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
            cursor = cursor.saturating_add(undone.len() as u64);
        }
        self.world = replayed;
        for id in touched_strokes {
            let obj = SceneObject::Stroke(id);
            if let Some(old) = self.entries.get(&obj).copied() {
                if old.visible {
                    delta.push_rect(old.layer, old.rect);
                }
                self.remove_entry(obj);
            }
            if let Some(shared) = self.world.strokes.get(&id).cloned() {
                let (layer, rect, visible) = self.index_stroke(id, &shared)?;
                if visible {
                    delta.push_rect(layer, rect);
                }
            }
        }
        for id in touched_media {
            let obj = SceneObject::Media(id);
            if let Some(old) = self.entries.get(&obj).copied() {
                if old.visible {
                    delta.push_rect(old.layer, old.rect);
                }
                self.remove_entry(obj);
            }
            if let Some(shared) = self.world.media.get(&id).cloned() {
                let (layer, rect, visible) = self.index_media(id, &shared)?;
                if visible {
                    delta.push_rect(layer, rect);
                }
            }
        }
        for id in touched_patches {
            let obj = SceneObject::Patch(id);
            if let Some(old) = self.entries.get(&obj).copied() {
                if old.visible {
                    delta.push_rect(old.layer, old.rect);
                }
                self.remove_entry(obj);
            }
            if let Some(shared) = self.world.patches.get(&id).cloned() {
                let (layer, rect, visible) = self.index_patch(id, &shared)?;
                if visible {
                    delta.push_rect(layer, rect);
                }
            }
        }
        self.rebuild_dirty_summaries();
        Ok(delta)
    }

    /// Incrementally reconcile a diverged history (e.g. peer-interleaved optimistic revision
    /// shifts or rollbacks) against `target` in-place without rebuilding unaffected objects or
    /// summary pyramid nodes.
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
            let Ok(old_page) = self.world.events_after(cursor, step) else {
                return Ok(None);
            };
            let Ok(new_page) = target.events_after(cursor, step) else {
                return Ok(None);
            };
            if old_page.len() != step || new_page.len() != step {
                return Ok(None);
            }
            let mut found = false;
            for (idx, (a, b)) in old_page.iter().zip(new_page.iter()).enumerate() {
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
            let mut pos = start_after;
            while pos < state.revision {
                let step = usize::try_from((state.revision - pos).min(MAX_EVENT_PAGE as u64)).unwrap_or(MAX_EVENT_PAGE);
                let page = state.events_after(pos, step).ok()?;
                if page.is_empty() {
                    return None;
                }
                for ev in page {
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
                pos = pos.saturating_add(page.len() as u64);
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
        for obj in plan.remove_objects {
            if let Some(old) = self.entries.get(&obj).copied() {
                if old.visible {
                    delta.push_rect(old.layer, old.rect);
                }
                self.remove_entry(obj);
            }
        }
        for entry in plan.insert_entries {
            if entry.visible {
                delta.push_rect(entry.layer, entry.rect);
            }
            self.insert_entry(entry);
        }
        self.rebuild_dirty_summaries();
        delta
    }

    fn index_stroke(&mut self, id: StrokeId, shared: &SharedStroke) -> Result<(u8, WorldRect, bool)> {
        let entry = build_stroke_entry(id, shared)?;
        let out = (entry.layer, entry.rect, entry.visible);
        self.insert_entry(entry);
        Ok(out)
    }

    fn index_media(&mut self, id: MediaId, shared: &SharedMedia) -> Result<(u8, WorldRect, bool)> {
        let entry = build_media_entry(id, shared)?;
        let out = (entry.layer, entry.rect, entry.visible);
        self.insert_entry(entry);
        Ok(out)
    }

    fn index_patch(&mut self, id: PatchId, shared: &SharedPatch) -> Result<(u8, WorldRect, bool)> {
        let entry = build_patch_entry(id, shared)?;
        let out = (entry.layer, entry.rect, entry.visible);
        self.insert_entry(entry);
        Ok(out)
    }

    fn insert_entry(&mut self, entry: IndexedEntry) {
        if let Some(old) = self.entries.insert(entry.object, entry)
            && old.visible
        {
            self.remove_from_grids(&old);
        }
        if entry.visible {
            self.add_to_grids(&entry);
        }
    }

    fn remove_entry(&mut self, obj: SceneObject) {
        if let Some(entry) = self.entries.remove(&obj)
            && entry.visible
        {
            self.remove_from_grids(&entry);
        }
    }

    fn set_object_visible(&mut self, obj: SceneObject, visible: bool, rev: u64) -> Option<(u8, WorldRect)> {
        let mut entry = self.entries.get(&obj).copied()?;
        if entry.visible == visible {
            entry.changed_rev = rev;
            self.entries.insert(obj, entry);
            return None;
        }
        if entry.visible {
            self.remove_from_grids(&entry);
        }
        entry.visible = visible;
        entry.changed_rev = rev;
        self.entries.insert(obj, entry);
        if visible {
            self.add_to_grids(&entry);
        }
        Some((entry.layer, entry.rect))
    }

    fn add_to_grids(&mut self, entry: &IndexedEntry) {
        let l = usize::from(entry.layer);
        let b = usize::from(entry.extent_bit);
        let (gx0, gx1, gy0, gy1) = direct_cell_range(entry.rect, entry.extent_bit);
        if let Some(layer_grid) = self.direct_grid.get_mut(l) {
            for gy in gy0..=gy1 {
                for gx in gx0..=gx1 {
                    let key = (entry.extent_bit, gy, gx);
                    if let Some(bucket) = layer_grid.get_mut(&key) {
                        bucket.push(entry.object, entry.rect);
                    } else {
                        layer_grid.insert(key, DirectBucket::new(entry.object, entry.rect));
                    }
                    self.total_references = self.total_references.saturating_add(1);
                }
            }
        }
        if let Some(bounds_slot) = self.layer_visible_bounds.get_mut(l) {
            *bounds_slot = Some(match *bounds_slot {
                Some(existing) => existing.union(&entry.rect),
                None => entry.rect,
            });
        }
        let lvl = usize::from(entry.leaf_level.min(MAX_SUMMARY_LEVEL));
        if let Some(lvl_slot) = self.layer_leaf_level_bounds.get_mut(l).and_then(|arr| arr.get_mut(lvl)) {
            *lvl_slot = Some(match *lvl_slot {
                Some(existing) => existing.union(&entry.rect),
                None => entry.rect,
            });
        }
        match entry.object {
            SceneObject::Media(id) => {
                self.visible_media.insert(id, entry.rect);
            }
            SceneObject::Patch(id) => {
                self.visible_patches.insert(id, entry.rect);
            }
            SceneObject::Stroke(_) => {}
        }
        if let Some(cnt) = self.layer_object_counts.get_mut(l) {
            *cnt = cnt.saturating_add(1);
        }
        if let Some(bc) = self.layer_bit_counts.get_mut(l).and_then(|arr| arr.get_mut(b)) {
            *bc = bc.saturating_add(1);
            if let Some(mask) = self.layer_populated_bits.get_mut(l) {
                *mask |= 1_u128 << b;
            }
            self.populated_bits |= 1_u128 << b;
        }
        let leaf_key = summary_cell_for_rect(entry.rect, entry.leaf_level);
        if let Some(slot) = self.summary_nodes.entry(leaf_key).or_default().ensure_slot(entry.layer) {
            slot.leaves.insert(entry.object);
        }
        self.mark_summary_chain_dirty(leaf_key, entry.layer, true);
    }

    fn remove_from_grids(&mut self, entry: &IndexedEntry) {
        let l = usize::from(entry.layer);
        let b = usize::from(entry.extent_bit);
        let (gx0, gx1, gy0, gy1) = direct_cell_range(entry.rect, entry.extent_bit);
        if let Some(layer_grid) = self.direct_grid.get_mut(l) {
            for gy in gy0..=gy1 {
                for gx in gx0..=gx1 {
                    let key = (entry.extent_bit, gy, gx);
                    let mut remove_bucket = false;
                    if let Some(bucket) = layer_grid.get_mut(&key)
                        && bucket.remove(entry.object).is_some()
                    {
                        self.total_references = self.total_references.saturating_sub(1);
                        remove_bucket = bucket.is_empty();
                    }
                    if remove_bucket {
                        layer_grid.remove(&key);
                    }
                }
            }
        }
        match entry.object {
            SceneObject::Media(id) => {
                self.visible_media.remove(&id);
            }
            SceneObject::Patch(id) => {
                self.visible_patches.remove(&id);
            }
            SceneObject::Stroke(_) => {}
        }
        if let Some(cnt) = self.layer_object_counts.get_mut(l) {
            *cnt = cnt.saturating_sub(1);
        }
        if let Some(bounds_slot) = self.layer_visible_bounds.get_mut(l) {
            if self.layer_object_counts.get(l).copied().unwrap_or(0) == 0 {
                *bounds_slot = None;
            } else if bounds_slot.is_some_and(|lb| rect_touches_boundary(&entry.rect, &lb)) {
                *bounds_slot = self.direct_grid.get(l).and_then(|g| {
                    let mut iter = g.values();
                    let first = iter.next()?.bounds;
                    Some(iter.fold(first, |acc, bucket| acc.union(&bucket.bounds)))
                });
            }
        }
        if let Some(bc) = self.layer_bit_counts.get_mut(l).and_then(|arr| arr.get_mut(b)) {
            *bc = bc.saturating_sub(1);
            if *bc == 0 {
                if let Some(mask) = self.layer_populated_bits.get_mut(l) {
                    *mask &= !(1_u128 << b);
                }
                if self.layer_populated_bits.iter().all(|m| (m & (1_u128 << b)) == 0) {
                    self.populated_bits &= !(1_u128 << b);
                }
            }
        }
        let lvl = usize::from(entry.leaf_level.min(MAX_SUMMARY_LEVEL));
        let b0 = (lvl.saturating_mul(3)).min(EXTENT_BIT_COUNT.saturating_sub(1));
        let b1 =
            if lvl == MAX_SUMMARY_LEVEL as usize { EXTENT_BIT_COUNT.saturating_sub(1) } else { b0.saturating_add(2).min(EXTENT_BIT_COUNT.saturating_sub(1)) };
        let lvl_has_any = self.layer_bit_counts.get(l).is_some_and(|arr| (b0..=b1).any(|bit| arr.get(bit).copied().unwrap_or(0) > 0));
        if let Some(lvl_slot) = self.layer_leaf_level_bounds.get_mut(l).and_then(|arr| arr.get_mut(lvl)) {
            if !lvl_has_any {
                *lvl_slot = None;
            } else if lvl_slot.is_some_and(|lb| rect_touches_boundary(&entry.rect, &lb)) {
                *lvl_slot = self.direct_grid.get(l).and_then(|g| {
                    let mut acc: Option<WorldRect> = None;
                    for (_, bucket) in g.range((b0 as u8, i128::MIN, i128::MIN)..=(b1 as u8, i128::MAX, i128::MAX)) {
                        acc = Some(match acc {
                            Some(cur) => cur.union(&bucket.bounds),
                            None => bucket.bounds,
                        });
                    }
                    acc
                });
            }
        }
        let leaf_key = summary_cell_for_rect(entry.rect, entry.leaf_level);
        if let Some(node) = self.summary_nodes.get_mut(&leaf_key)
            && let Some(slot) = node.slot_mut(entry.layer)
        {
            slot.leaves.remove(&entry.object);
        }
        self.mark_summary_chain_dirty(leaf_key, entry.layer, false);
    }

    fn mark_summary_chain_dirty(&mut self, leaf: SummaryKey, layer: u8, adding: bool) {
        if usize::from(layer) >= LAYER_COUNT {
            return;
        }
        let bit = 1u8 << layer;
        let mut cur = leaf;
        loop {
            if adding {
                self.summary_nodes.entry(cur).or_default().ensure_slot(layer);
            }
            *self.dirty_summary.entry(cur).or_insert(0) |= bit;
            let Some((parent_key, sub_idx)) = cur.parent() else {
                break;
            };
            if adding && let Some(pslot) = self.summary_nodes.entry(parent_key).or_default().ensure_slot(layer) {
                pslot.child_mask |= 1_u64 << sub_idx;
            }
            cur = parent_key;
        }
    }

    fn rebuild_dirty_summaries(&mut self) {
        if self.dirty_summary.is_empty() {
            return;
        }
        // `SummaryKey` orders by `level` ascending, so draining a `BTreeMap` processes strictly bottom-up!
        let dirty: Vec<(SummaryKey, u8)> = std::mem::take(&mut self.dirty_summary).into_iter().collect();
        for (key, layer_mask) in dirty {
            let mut m = layer_mask;
            while m != 0 {
                let layer = m.trailing_zeros() as u8;
                m &= m - 1;
                self.recompute_summary_node_layer(key, layer);
            }
        }
    }

    fn recompute_summary_node_layer(&mut self, key: SummaryKey, layer: u8) {
        if usize::from(layer) >= LAYER_COUNT {
            return;
        }
        let Some((leaves, old_mask)) =
            self.summary_nodes.get(&key).and_then(|node| node.slot(layer)).map(|slot| (slot.leaves.iter().copied().collect::<Vec<_>>(), slot.child_mask))
        else {
            return;
        };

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
                let Some(cslot) = self.summary_nodes.get(&ckey).and_then(|n| n.slot(layer)) else {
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

        let children_summary =
            (child_count > 0).then_some(SummaryEpoch { layer, min_rev: child_min_rev, max_rev: child_max_rev, object_count: child_count, cells: child_cells });

        let mut leaf_items: Vec<(ChronologicalKey, SceneObject)> = Vec::with_capacity(leaves.len());
        for obj in &leaves {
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
                    let (_, sub, px) = child_ordered[c_idx];
                    c_idx += 1;
                    if let Some(dst) = grid.get_mut(usize::from(sub)) {
                        let inv = 1.0 - px[3];
                        dst[0] = (px[0] + dst[0] * inv).clamp(0.0, 1.0);
                        dst[1] = (px[1] + dst[1] * inv).clamp(0.0, 1.0);
                        dst[2] = (px[2] + dst[2] * inv).clamp(0.0, 1.0);
                        dst[3] = (px[3] + dst[3] * inv).clamp(0.0, 1.0);
                    }
                } else {
                    let (_, obj) = leaf_items[l_idx];
                    l_idx += 1;
                    self.splat_object_into_grid(obj, key, &mut grid);
                }
            }
            let mut sum = [0.0f32; 4];
            for px in &grid {
                for c in 0..4 {
                    sum[c] += px[c];
                }
            }
            let avg = [sum[0] / 64.0, sum[1] / 64.0, sum[2] / 64.0, sum[3] / 64.0];
            if avg[3] > 0.0 || count > 0 {
                total_pixel = Some((min_rev, max_rev, count, avg));
            }
        }

        let mut remove_node = false;
        if leaves.is_empty() && new_mask == 0 {
            if let Some(node) = self.summary_nodes.get_mut(&key) {
                if let Some(slot_opt) = node.layers.get_mut(usize::from(layer)) {
                    *slot_opt = None;
                }
                remove_node = node.is_empty();
            }
            if let Some((pkey, sub)) = key.parent()
                && let Some(pnode) = self.summary_nodes.get_mut(&pkey)
                && let Some(pslot) = pnode.slot_mut(layer)
            {
                pslot.child_mask &= !(1_u64 << sub);
            }
        } else if let Some(node) = self.summary_nodes.get_mut(&key)
            && let Some(slot) = node.slot_mut(layer)
        {
            slot.child_mask = new_mask;
            slot.children_summary = children_summary;
            slot.total_pixel = total_pixel;
        }
        if remove_node {
            self.summary_nodes.remove(&key);
        }
    }

    fn splat_object_into_grid(&self, obj: SceneObject, key: SummaryKey, grid: &mut [[f32; 4]; 64]) {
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
                let Some(shared) = self.world.strokes.get(&id) else {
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
                let preserve_alpha = self.world.media.get(&id).is_some_and(|m| m.media.preserve_alpha);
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
                let Some(shared) = self.world.patches.get(&id) else {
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

    /// Query all direct objects AND bounded sub-pixel per-layer micro-summaries intersecting `tile.physical_rect()`.
    /// Direct and summary sets are strictly disjoint (`extent_bit >= cut_level * 3` vs `< cut_level * 3`).
    pub fn query_tile(&self, tile: TileKey) -> TileQuery {
        self.query_rect_at_pitch(tile.physical_rect(), pixel_ticks(tile.lod))
    }

    /// Return a bitmask of layers (`1 << layer`) that contain at least one visible direct object
    /// or sub-pixel summary intersecting `tile.physical_rect()`.
    pub fn tile_populated_layer_mask(&self, tile: TileKey) -> u8 {
        let mut mask = 0u8;
        for (l, &cnt) in self.layer_object_counts.iter().enumerate() {
            if cnt > 0 && self.layer_tile_has_content(LayerTileKey::new(tile, l as u8)) {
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

    fn for_each_layer_direct_bucket<F>(&self, layer: usize, query_rect: WorldRect, direct_min_bit: u8, mut f: F) -> bool
    where
        F: FnMut(&DirectBucket) -> bool,
    {
        if direct_min_bit >= 128 {
            return false;
        }
        let Some(layer_bounds) = self.layer_visible_bounds.get(layer).copied().flatten() else {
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
        let Some(layer_grid) = self.direct_grid.get(layer) else {
            return false;
        };
        let mut bits = self.layer_populated_bits.get(layer).copied().unwrap_or(0) >> direct_min_bit;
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
                            if let Some(bucket) = layer_grid.get(&(bit, gy, gx))
                                && bucket.bounds.intersects(&query_rect)
                                && f(bucket)
                            {
                                return true;
                            }
                        }
                    }
                } else if ny <= 16 {
                    for gy in gy0..=gy1 {
                        for (_, bucket) in layer_grid.range((bit, gy, gx0)..=(bit, gy, gx1)) {
                            if bucket.bounds.intersects(&query_rect) && f(bucket) {
                                return true;
                            }
                        }
                    }
                } else {
                    for (&(_, _, gx), bucket) in layer_grid.range((bit, gy0, gx0)..=(bit, gy1, gx1)) {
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

    /// Return `true` iff ANY visible indexed object (stroke, media, or raster patch) on `layer`
    /// intersects `rect` regardless of object scale/extent (including sub-pixel deep-zoom objects).
    /// Read-only query across all populated scale buckets (`EW24-07`).
    pub fn layer_rect_has_any_object(&self, layer: u8, rect: WorldRect) -> bool {
        let l = usize::from(layer);
        if l >= LAYER_COUNT || self.layer_object_counts.get(l).copied().unwrap_or(0) == 0 {
            return false;
        }
        self.for_each_layer_direct_bucket(l, rect, 0, |bucket| bucket.rects.iter().any(|r| r.intersects(&rect)))
    }

    fn layer_has_subpixel_bounds_intersecting(&self, layer: usize, cut_level: u8, rect: WorldRect) -> bool {
        let direct_min_bit = cut_level.saturating_mul(3);
        let layer_bits = self.layer_populated_bits.get(layer).copied().unwrap_or(0);
        let subpixel_mask = if direct_min_bit >= 128 { u128::MAX } else { (1_u128 << direct_min_bit) - 1 };
        let mut rem = layer_bits & subpixel_mask;
        if rem == 0 {
            return false;
        }
        let Some(level_bounds) = self.layer_leaf_level_bounds.get(layer) else {
            return false;
        };
        while rem != 0 {
            let bit = rem.trailing_zeros() as u8;
            let lvl = (bit / 3).min(MAX_SUMMARY_LEVEL);
            let lvl_shift = u32::from(lvl) * 3;
            let lvl_mask = if lvl_shift < 128 { 0b111_u128.checked_shl(lvl_shift).unwrap_or(0) } else { 0 };
            rem &= !lvl_mask;
            if level_bounds.get(usize::from(lvl)).copied().flatten().is_some_and(|b| b.intersects(&rect)) {
                return true;
            }
        }
        false
    }

    fn layer_rect_has_content(&self, rect: WorldRect, lod: u8, layer: u8) -> bool {
        let l = usize::from(layer);
        if l >= LAYER_COUNT || self.layer_object_counts.get(l).copied().unwrap_or(0) == 0 {
            return false;
        }
        if !self.layer_visible_bounds.get(l).copied().flatten().is_some_and(|lb| lb.intersects(&rect)) {
            return false;
        }
        let tile_bit = floor_log2_u128(pixel_ticks(lod).max(1) as u128);
        let cut_level = (tile_bit / 3).min(MAX_SUMMARY_LEVEL);
        let direct_min_bit = cut_level.saturating_mul(3);

        if self.for_each_layer_direct_bucket(l, rect, direct_min_bit, |bucket| bucket.rects.iter().any(|r| r.intersects(&rect))) {
            return true;
        }

        if cut_level == 0 || self.summary_nodes.is_empty() || !self.layer_has_subpixel_bounds_intersecting(l, cut_level, rect) {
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
                if self.summary_nodes.get(&skey).and_then(|n| n.slot(layer)).is_some() {
                    frontier.push_back(skey);
                }
            }
        }
        let mut visited = 0usize;
        while let Some(skey) = frontier.pop_front() {
            let Some(slot) = self.summary_nodes.get(&skey).and_then(|n| n.slot(layer)) else {
                continue;
            };
            visited += 1;
            if skey.level == cut_level || visited + frontier.len() >= MAX_SUMMARY_NODES_PER_TILE {
                if skey.level == cut_level {
                    if slot.children_summary.as_ref().is_some_and(|ep| !ep.cells.is_empty()) {
                        return true;
                    }
                } else if self.has_capped_subpixel_summary_for_layer(skey, cut_level, layer) {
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
                    && self.summary_nodes.get(&child).and_then(|n| n.slot(layer)).is_some()
                {
                    frontier.push_back(child);
                }
            }
        }
        false
    }

    /// Query direct objects AND bounded sub-pixel micro-summaries for ONE specific `layer`
    /// intersecting `tile.physical_rect()`, skipping all other layers completely.
    pub fn query_tile_layer(&self, tile: TileKey, layer: u8) -> LayerTileQuery {
        let l = usize::from(layer);
        if l >= LAYER_COUNT || self.layer_object_counts.get(l).copied().unwrap_or(0) == 0 {
            return LayerTileQuery { layer, direct: Vec::new(), summaries: Vec::new(), summary_nodes_visited: 0 };
        }
        let rect = tile.physical_rect();
        if !self.layer_visible_bounds.get(l).copied().flatten().is_some_and(|lb| lb.intersects(&rect)) {
            return LayerTileQuery { layer, direct: Vec::new(), summaries: Vec::new(), summary_nodes_visited: 0 };
        }
        let tile_bit = floor_log2_u128(pixel_ticks(tile.lod).max(1) as u128);
        let cut_level = (tile_bit / 3).min(MAX_SUMMARY_LEVEL);
        let direct_min_bit = cut_level.saturating_mul(3);

        let mut seen = BTreeSet::new();
        let mut direct = Vec::new();
        self.for_each_layer_direct_bucket(l, rect, direct_min_bit, |bucket| {
            for (r, &obj) in bucket.rects.iter().zip(bucket.objects.iter()) {
                if r.intersects(&rect) && seen.insert(obj) {
                    direct.push(obj);
                }
            }
            false
        });

        let mut summaries = Vec::new();
        let mut summary_nodes_visited = 0usize;
        if cut_level > 0 && !self.summary_nodes.is_empty() && self.layer_has_subpixel_bounds_intersecting(l, cut_level, rect) {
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
                    if self.summary_nodes.get(&skey).and_then(|n| n.slot(layer)).is_some() {
                        frontier.push_back(skey);
                    }
                }
            }
            while let Some(skey) = frontier.pop_front() {
                let Some(slot) = self.summary_nodes.get(&skey).and_then(|n| n.slot(layer)) else {
                    continue;
                };
                summary_nodes_visited += 1;
                if skey.level == cut_level || summary_nodes_visited + frontier.len() >= MAX_SUMMARY_NODES_PER_TILE {
                    if skey.level == cut_level {
                        if let Some(epoch) = &slot.children_summary
                            && !epoch.cells.is_empty()
                        {
                            summaries.push((skey, epoch.clone()));
                        }
                    } else {
                        self.collect_capped_subpixel_summary_for_layer(skey, cut_level, layer, &mut summaries);
                    }
                    continue;
                }
                let mut m = slot.child_mask;
                while m != 0 {
                    let sub = m.trailing_zeros() as u8;
                    m &= m - 1;
                    if let Some(child) = skey.child(sub)
                        && child.world_rect().intersects(&rect)
                        && self.summary_nodes.get(&child).and_then(|n| n.slot(layer)).is_some()
                    {
                        frontier.push_back(child);
                    }
                }
            }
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

        // 1. Query per-layer octave-bucketed direct spatial grids for `extent_bit >= direct_min_bit`.
        let mut seen = BTreeSet::new();
        let mut direct = Vec::new();
        for l in 0..LAYER_COUNT {
            if self.layer_object_counts.get(l).copied().unwrap_or(0) == 0 {
                continue;
            }
            self.for_each_layer_direct_bucket(l, rect, direct_min_bit, |bucket| {
                for (r, &obj) in bucket.rects.iter().zip(bucket.objects.iter()) {
                    if r.intersects(&rect) && seen.insert(obj) {
                        direct.push(obj);
                    }
                }
                false
            });
        }

        // 2. Bounded sparse walk for sub-pixel objects (`leaf_level < cut_level`), emitting per-layer summaries.
        let mut summaries = Vec::new();
        let mut summary_nodes_visited = 0usize;
        let subpixel_mask = if direct_min_bit >= 128 { u128::MAX } else { (1_u128 << direct_min_bit) - 1 };
        if cut_level > 0 && (self.populated_bits & subpixel_mask) != 0 {
            let start_level = cut_level.saturating_add(2).min(MAX_SUMMARY_LEVEL);
            let span = SummaryKey::cell_span(start_level);
            let cx0 = rect.min_x.div_euclid(span);
            let cx1 = rect.max_x.div_euclid(span);
            let cy0 = rect.min_y.div_euclid(span);
            let cy1 = rect.max_y.div_euclid(span);
            let mut frontier = VecDeque::new();
            for cy in cy0..=cy1 {
                for cx in cx0..=cx1 {
                    let key = SummaryKey { level: start_level, cx, cy };
                    if self.summary_nodes.contains_key(&key) {
                        frontier.push_back(key);
                    }
                }
            }
            while let Some(key) = frontier.pop_front() {
                let Some(node) = self.summary_nodes.get(&key) else { continue };
                summary_nodes_visited += 1;
                if key.level == cut_level || summary_nodes_visited + frontier.len() >= MAX_SUMMARY_NODES_PER_TILE {
                    if key.level == cut_level {
                        for slot in node.layers.iter().flatten() {
                            if let Some(epoch) = &slot.children_summary
                                && !epoch.cells.is_empty()
                            {
                                summaries.push((key, epoch.clone()));
                            }
                        }
                    } else {
                        self.collect_capped_subpixel_summary(key, cut_level, &mut summaries);
                    }
                    continue;
                }
                let mut m = node.union_child_mask();
                while m != 0 {
                    let sub = m.trailing_zeros() as u8;
                    m &= m - 1;
                    if let Some(child) = key.child(sub)
                        && child.world_rect().intersects(&rect)
                        && self.summary_nodes.contains_key(&child)
                    {
                        frontier.push_back(child);
                    }
                }
            }
        }

        TileQuery { direct, summaries, summary_nodes_visited }
    }

    fn collect_capped_subpixel_summary(&self, key: SummaryKey, cut_level: u8, out: &mut Vec<(SummaryKey, SummaryEpoch)>) {
        let Some(node) = self.summary_nodes.get(&key) else {
            return;
        };
        if key.level <= cut_level {
            for slot in node.layers.iter().flatten() {
                if let Some(epoch) = &slot.children_summary
                    && !epoch.cells.is_empty()
                {
                    out.push((key, epoch.clone()));
                }
            }
            return;
        }
        // Build sparse per-layer 8×8 summaries over `key` using only children whose subtree contains `< cut_level` objects.
        for layer_idx in 0..LAYER_COUNT {
            self.collect_capped_subpixel_summary_for_layer(key, cut_level, layer_idx as u8, out);
        }
    }

    fn collect_capped_subpixel_summary_for_layer(&self, key: SummaryKey, cut_level: u8, layer: u8, out: &mut Vec<(SummaryKey, SummaryEpoch)>) {
        let Some(slot) = self.summary_nodes.get(&key).and_then(|n| n.slot(layer)) else {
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
            let Some(cslot) = self.summary_nodes.get(&child).and_then(|n| n.slot(layer)) else {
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

    fn has_capped_subpixel_summary_for_layer(&self, key: SummaryKey, cut_level: u8, layer: u8) -> bool {
        let Some(slot) = self.summary_nodes.get(&key).and_then(|n| n.slot(layer)) else {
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
            if let Some(epoch) = self.summary_nodes.get(&child).and_then(|n| n.slot(layer)).and_then(|s| s.children_summary.as_ref())
                && epoch.average_pixel()[3] > 0.0
            {
                return true;
            }
        }
        false
    }

    /// Split a layer-0 summary cell's sub-pixel objects around `split_revs`.
    pub fn split_summary_epochs(&self, key: SummaryKey, split_revs: &[u64]) -> Vec<SummaryEpoch> {
        self.split_summary_epochs_for_layer(key, 0, split_revs)
    }

    /// Split a summary cell's sub-pixel objects on `layer` around `split_revs` when one
    /// or more direct objects on the SAME `layer` straddle `(epoch.min_rev, epoch.max_rev)`.
    pub fn split_summary_epochs_for_layer(&self, key: SummaryKey, layer: u8, split_revs: &[u64]) -> Vec<SummaryEpoch> {
        if usize::from(layer) >= LAYER_COUNT {
            return Vec::new();
        }
        let mut objs = Vec::new();
        self.collect_subtree_objects(key, layer, &mut objs, MAX_INTERLEAVED_EXPAND);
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
                self.splat_object_into_grid(obj, key, &mut grid);
            }
            let cells: Vec<(u8, [f32; 4])> = grid.iter().enumerate().filter(|(_, px)| px[3] > 0.0).map(|(i, &px)| (i as u8, px)).collect();
            if !cells.is_empty() {
                out.push(SummaryEpoch { layer, min_rev, max_rev, object_count: bucket.len() as u32, cells });
            }
        }
        out
    }

    fn collect_subtree_objects(&self, root: SummaryKey, layer: u8, out: &mut Vec<(ChronologicalKey, SceneObject)>, limit: usize) {
        let mut stack = Vec::new();
        if let Some(slot) = self.summary_nodes.get(&root).and_then(|n| n.slot(layer)) {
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
            let Some(slot) = self.summary_nodes.get(&k).and_then(|n| n.slot(layer)) else {
                continue;
            };
            for &obj in &slot.leaves {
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

    /// Query all visible media intersecting a viewport world rect (used for media frame discovery).
    pub fn query_world_rect_media(&self, rect: WorldRect) -> Vec<MediaId> {
        let mut out = Vec::new();
        for (&id, r) in &self.visible_media {
            if r.intersects(&rect) {
                out.push(id);
            }
        }
        out
    }

    /// Query all visible raster patches intersecting a viewport world rect (used for patch blob discovery).
    pub fn query_world_rect_patches(&self, rect: WorldRect) -> Vec<PatchId> {
        let mut out = Vec::new();
        for (&id, r) in &self.visible_patches {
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
        for &obj in &query.direct {
            if let Some(e) = self.entries.get(&obj)
                && e.visible
                && e.layer == key.layer
            {
                direct_items.push((ChronologicalKey::entry(e), obj, e.changed_rev));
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
    let rect = stroke_world_rect(&shared.stroke).map_err(|e| err(e.to_string()))?;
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
        // Verify sparse node slots: layers 1..=4, 6, 7 remain None!
        for node in index.summary_nodes.values() {
            for empty_layer in [1usize, 2, 3, 4, 6, 7] {
                assert!(node.layers[empty_layer].is_none(), "unpopulated layer {empty_layer} must stay None");
            }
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
        assert_eq!(idx.layer_visible_bounds[0], idx.entry(SceneObject::Stroke(s_l0_a_id)).map(|e| e.rect));

        // Hide last stroke on L2, media on L3, patch on L4 -> layer bounds clear to None and queries empty.
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetStrokeVisible { stroke: s_l2_id, visible: false });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetMediaVisible { media: m_id, visible: false });
        let _ = apply_edit_both(&mut world, &mut idx, 1, Edit::SetPatchVisible { patch: p_id, visible: false });
        assert!(idx.layer_visible_bounds[2].is_none());
        assert!(idx.direct_grid[2].is_empty());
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
        assert_eq!(idx.layer_visible_bounds, fresh.layer_visible_bounds);
        assert_eq!(idx.layer_leaf_level_bounds, fresh.layer_leaf_level_bounds);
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
        assert_eq!(idx.layer_leaf_level_bounds, fresh.layer_leaf_level_bounds);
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
