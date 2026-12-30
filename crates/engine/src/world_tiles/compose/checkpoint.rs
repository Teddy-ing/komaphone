//! Per-layer baked history checkpoints (`TRL-CHK` Approach 3) and monotonic Review
//! forward-stamping state (`REV-01`).
//!
//! Checkpoints store premultiplied, un-dithered `260×260` `Rgba16Unorm` (`540,800` B)
//! snapshots of exact chronological layer prefixes, strictly fenced by `scope_gen`
//! (`HIC-07`) and bounded by `TileBudget::checkpoint_cache_bytes` via deterministic
//! LRU eviction across `(LayerTileKey, SlotKind)`. Dithering is applied ONCE at the
//! final `pack_world_layer_tile_rgba8` step.
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use photocraft_scene::shared::PatchKind;
use photocraft_scene::spatial::TILE_PHYSICAL;

use super::super::LayerTileKey;
use super::super::index::{ChronologicalKey, WorldSceneIndex};
use super::{PlanItem, TILE_PIXELS};

/// Milestone checkpoint cadence in rendered items per `(tile, layer)`.
pub const CHECKPOINT_STRIDE: usize = 50;

/// Minimum static prefix length required before allocating a live milestone rung.
pub const CHECKPOINT_MIN_ITEMS: usize = 50;

/// Maximum sorted historical milestone rungs retained per `(tile, layer)` stack.
pub const MAX_RUNGS_PER_TILE: usize = 3;

/// Number of `u16` channels in one `260×260` premultiplied `Rgba16Unorm` checkpoint.
pub const CHECKPOINT_RGBA16_LEN: usize = TILE_PIXELS * 4;

/// Exact payload size in bytes of one `260×260` premultiplied `Rgba16Unorm` checkpoint (`540,800` B).
pub const CHECKPOINT_RGBA16_BYTES: usize = CHECKPOINT_RGBA16_LEN * std::mem::size_of::<u16>();

const KCHK01_TAG: &[u8; 7] = b"KCHK01\0";

/// One premultiplied, un-dithered `Rgba16Unorm` baked history checkpoint for a
/// `(tile, layer)` chronological prefix `0..prefix_len` ending at `cutoff_rev`.
#[derive(Clone, Debug)]
pub struct BakedLayerCheckpoint {
    pub cutoff_rev: u64,
    pub prefix_len: usize,
    pub prefix_fingerprint: [u8; 32],
    /// `260 * 260 * 4` premultiplied un-dithered `Rgba16Unorm` (`540,800` B).
    pub rgba16: Arc<Vec<u16>>,
}

/// Identifies a specific checkpoint slot inside a [`TileCheckpointStack`] for LRU tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotKind {
    /// Historical milestone rung keyed by its exact `cutoff_rev`.
    Milestone(u64),
    /// Dedicated monotonic forward-stepping Review head slot.
    ReviewHead,
}

#[derive(Clone, Debug)]
struct StoredCheckpoint {
    checkpoint: BakedLayerCheckpoint,
    rendered_objects: usize,
    last_used: u64,
}

/// Per-`(tile, layer)` checkpoint stack holding up to [`MAX_RUNGS_PER_TILE`] sorted
/// historical milestone rungs plus a dedicated `review_head` slot for Review playback.
#[derive(Clone, Debug, Default)]
pub struct TileCheckpointStack {
    rungs: Vec<StoredCheckpoint>,
    review_head: Option<StoredCheckpoint>,
}

impl TileCheckpointStack {
    /// Iterate resident milestone rungs in ascending `cutoff_rev` order.
    pub fn rungs(&self) -> impl Iterator<Item = &BakedLayerCheckpoint> {
        self.rungs.iter().map(|s| &s.checkpoint)
    }

    /// Number of resident milestone rungs (`0..=MAX_RUNGS_PER_TILE`).
    pub fn rung_count(&self) -> usize {
        self.rungs.len()
    }

    /// Resident Review head checkpoint, if any.
    pub fn review_head(&self) -> Option<&BakedLayerCheckpoint> {
        self.review_head.as_ref().map(|s| &s.checkpoint)
    }

    /// Return `true` when neither milestone rungs nor `review_head` are resident.
    pub fn is_empty(&self) -> bool {
        self.rungs.is_empty() && self.review_head.is_none()
    }
}

/// Lightweight read-only observability counters for [`BakedCheckpointStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BakedCheckpointStats {
    pub used_bytes: usize,
    pub resident_rungs: usize,
    pub resident_review_heads: usize,
    pub milestone_hits: u64,
    pub review_head_hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub review_disk_writes_skipped: u64,
    pub prefix_items_skipped: u64,
    pub tail_items_replayed: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct CheckpointCandidate {
    pub(super) slot: SlotKind,
    pub(super) cutoff_rev: u64,
    pub(super) prefix_len: usize,
    pub(super) prefix_fingerprint: [u8; 32],
}

/// Scope-fenced (`HIC-07`), byte-bounded LRU store of per-layer [`BakedLayerCheckpoint`]s
/// shared between `WorldTileManager` and its background `WorkerPool` via `Arc<Mutex<...>>`.
pub struct BakedCheckpointStore {
    scope_gen: u64,
    budget_bytes: usize,
    used_bytes: usize,
    resident_rungs: usize,
    resident_review_heads: usize,
    lru_tick: u64,
    entries: HashMap<LayerTileKey, TileCheckpointStack>,
    lru_order: BTreeMap<u64, (LayerTileKey, SlotKind)>,
    milestone_hits: u64,
    review_head_hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
    review_disk_writes_skipped: u64,
    prefix_items_skipped: u64,
    tail_items_replayed: u64,
}

impl BakedCheckpointStore {
    /// Construct a new store fenced to `scope_gen` with a hard `budget_bytes` memory cap.
    pub fn new(budget_bytes: usize, scope_gen: u64) -> Self {
        Self {
            scope_gen,
            budget_bytes,
            used_bytes: 0,
            resident_rungs: 0,
            resident_review_heads: 0,
            lru_tick: 0,
            entries: HashMap::new(),
            lru_order: BTreeMap::new(),
            milestone_hits: 0,
            review_head_hits: 0,
            misses: 0,
            inserts: 0,
            evictions: 0,
            review_disk_writes_skipped: 0,
            prefix_items_skipped: 0,
            tail_items_replayed: 0,
        }
    }

    #[inline]
    pub fn scope_gen(&self) -> u64 {
        self.scope_gen
    }

    #[inline]
    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Atomically clear all resident checkpoints and re-fence to `new_scope_gen` (`HIC-07`).
    pub fn reset_scope(&mut self, new_scope_gen: u64) {
        self.scope_gen = new_scope_gen;
        self.clear();
    }

    /// Drop all resident checkpoints without changing `scope_gen`.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru_order.clear();
        self.used_bytes = 0;
        self.resident_rungs = 0;
        self.resident_review_heads = 0;
    }

    /// Read-only snapshot of occupancy and hit/miss/eviction metrics.
    pub fn stats(&self) -> BakedCheckpointStats {
        BakedCheckpointStats {
            used_bytes: self.used_bytes,
            resident_rungs: self.resident_rungs,
            resident_review_heads: self.resident_review_heads,
            milestone_hits: self.milestone_hits,
            review_head_hits: self.review_head_hits,
            misses: self.misses,
            inserts: self.inserts,
            evictions: self.evictions,
            review_disk_writes_skipped: self.review_disk_writes_skipped,
            prefix_items_skipped: self.prefix_items_skipped,
            tail_items_replayed: self.tail_items_replayed,
        }
    }

    /// Read-only view of the stack for `key` if `scope_gen` matches.
    pub fn stack(&self, scope_gen: u64, key: LayerTileKey) -> Option<&TileCheckpointStack> {
        if self.scope_gen != scope_gen {
            return None;
        }
        self.entries.get(&key)
    }

    fn next_tick(&mut self) -> u64 {
        self.lru_tick = self.lru_tick.saturating_add(1);
        self.lru_tick
    }

    /// Scope-fenced direct slot lookup (touches LRU when found).
    pub fn lookup(&mut self, scope_gen: u64, key: LayerTileKey, slot: SlotKind) -> Option<BakedLayerCheckpoint> {
        if self.scope_gen != scope_gen {
            return None;
        }
        let next = self.lru_tick.saturating_add(1);
        let (old_tick, ckpt) = {
            let stack = self.entries.get_mut(&key)?;
            let stored = match slot {
                SlotKind::ReviewHead => stack.review_head.as_mut()?,
                SlotKind::Milestone(cutoff_rev) => stack.rungs.iter_mut().find(|r| r.checkpoint.cutoff_rev == cutoff_rev)?,
            };
            let old = stored.last_used;
            stored.last_used = next;
            (old, stored.checkpoint.clone())
        };
        self.lru_tick = next;
        self.lru_order.remove(&old_tick);
        self.lru_order.insert(next, (key, slot));
        Some(ckpt)
    }

    /// Scope-fenced checkpoint insert enforcing `MAX_RUNGS_PER_TILE` and `budget_bytes`.
    pub fn insert(&mut self, scope_gen: u64, key: LayerTileKey, slot: SlotKind, checkpoint: BakedLayerCheckpoint) -> bool {
        let rendered = checkpoint.prefix_len;
        self.insert_with_rendered_objects(scope_gen, key, slot, checkpoint, rendered)
    }

    pub(super) fn candidate_descriptors(
        &self,
        scope_gen: u64,
        key: LayerTileKey,
        is_review: bool,
        target_rev: u64,
    ) -> Option<(bool, Vec<CheckpointCandidate>)> {
        if self.scope_gen != scope_gen {
            return None;
        }
        let can_store = self.budget_bytes >= CHECKPOINT_RGBA16_BYTES;
        let Some(stack) = self.entries.get(&key) else {
            return Some((can_store, Vec::new()));
        };
        let mut out = Vec::with_capacity(stack.rungs.len().saturating_add(usize::from(is_review)));
        if is_review
            && let Some(head) = stack.review_head.as_ref()
            && head.checkpoint.cutoff_rev <= target_rev
        {
            out.push(CheckpointCandidate {
                slot: SlotKind::ReviewHead,
                cutoff_rev: head.checkpoint.cutoff_rev,
                prefix_len: head.checkpoint.prefix_len,
                prefix_fingerprint: head.checkpoint.prefix_fingerprint,
            });
        }
        for rung in stack.rungs.iter().rev() {
            if rung.checkpoint.cutoff_rev <= target_rev {
                out.push(CheckpointCandidate {
                    slot: SlotKind::Milestone(rung.checkpoint.cutoff_rev),
                    cutoff_rev: rung.checkpoint.cutoff_rev,
                    prefix_len: rung.checkpoint.prefix_len,
                    prefix_fingerprint: rung.checkpoint.prefix_fingerprint,
                });
            }
        }
        Some((can_store, out))
    }

    pub(super) fn fetch_verified(
        &mut self,
        scope_gen: u64,
        key: LayerTileKey,
        slot: SlotKind,
        cutoff_rev: u64,
        prefix_fingerprint: [u8; 32],
    ) -> Option<(Arc<Vec<u16>>, usize)> {
        if self.scope_gen != scope_gen {
            return None;
        }
        let next = self.lru_tick.saturating_add(1);
        let (old_tick, rgba16, rendered_objects, prefix_len) = {
            let stack = self.entries.get_mut(&key)?;
            let stored = match slot {
                SlotKind::ReviewHead => stack.review_head.as_mut()?,
                SlotKind::Milestone(c) => stack.rungs.iter_mut().find(|r| r.checkpoint.cutoff_rev == c)?,
            };
            if stored.checkpoint.cutoff_rev != cutoff_rev || stored.checkpoint.prefix_fingerprint != prefix_fingerprint {
                return None;
            }
            let old = stored.last_used;
            stored.last_used = next;
            (old, Arc::clone(&stored.checkpoint.rgba16), stored.rendered_objects, stored.checkpoint.prefix_len)
        };
        self.lru_tick = next;
        self.lru_order.remove(&old_tick);
        self.lru_order.insert(next, (key, slot));
        match slot {
            SlotKind::ReviewHead => {
                self.review_head_hits = self.review_head_hits.saturating_add(1);
            }
            SlotKind::Milestone(_) => {
                self.milestone_hits = self.milestone_hits.saturating_add(1);
            }
        }
        self.prefix_items_skipped = self.prefix_items_skipped.saturating_add(prefix_len as u64);
        Some((rgba16, rendered_objects))
    }

    pub(super) fn insert_with_rendered_objects(
        &mut self,
        scope_gen: u64,
        key: LayerTileKey,
        slot: SlotKind,
        checkpoint: BakedLayerCheckpoint,
        rendered_objects: usize,
    ) -> bool {
        if self.scope_gen != scope_gen || checkpoint.rgba16.len() != CHECKPOINT_RGBA16_LEN {
            return false;
        }
        let bytes = CHECKPOINT_RGBA16_BYTES;
        if bytes > self.budget_bytes {
            return false;
        }
        let norm_slot = match slot {
            SlotKind::ReviewHead => SlotKind::ReviewHead,
            SlotKind::Milestone(_) => SlotKind::Milestone(checkpoint.cutoff_rev),
        };

        // 1. Remove any existing entry for the exact same `(key, norm_slot)` so updates
        //    replace in-place without counting as an eviction.
        if let Some(stack) = self.entries.get_mut(&key) {
            match norm_slot {
                SlotKind::ReviewHead => {
                    if let Some(old) = stack.review_head.take() {
                        self.lru_order.remove(&old.last_used);
                        self.used_bytes = self.used_bytes.saturating_sub(bytes);
                        self.resident_review_heads = self.resident_review_heads.saturating_sub(1);
                    }
                }
                SlotKind::Milestone(cutoff) => {
                    if let Some(pos) = stack.rungs.iter().position(|r| r.checkpoint.cutoff_rev == cutoff) {
                        let old = stack.rungs.remove(pos);
                        self.lru_order.remove(&old.last_used);
                        self.used_bytes = self.used_bytes.saturating_sub(bytes);
                        self.resident_rungs = self.resident_rungs.saturating_sub(1);
                    }
                }
            }
            // 2. Enforce `MAX_RUNGS_PER_TILE` via minimax replay-gap thinning.
            if matches!(norm_slot, SlotKind::Milestone(_)) && stack.rungs.len() >= MAX_RUNGS_PER_TILE {
                let drop_idx = pick_rung_to_evict(&stack.rungs, &checkpoint);
                if drop_idx < stack.rungs.len() {
                    let dropped = stack.rungs.remove(drop_idx);
                    self.lru_order.remove(&dropped.last_used);
                    self.used_bytes = self.used_bytes.saturating_sub(bytes);
                    self.resident_rungs = self.resident_rungs.saturating_sub(1);
                    self.evictions = self.evictions.saturating_add(1);
                }
            }
            if stack.is_empty() {
                self.entries.remove(&key);
            }
        }

        // 3. Enforce global `budget_bytes` via deterministic LRU eviction across `(LayerTileKey, SlotKind)`.
        while self.used_bytes.saturating_add(bytes) > self.budget_bytes {
            let Some((_, (victim_key, victim_slot))) = self.lru_order.pop_first() else {
                break;
            };
            if self.remove_slot_without_lru(victim_key, victim_slot) {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        if self.used_bytes.saturating_add(bytes) > self.budget_bytes {
            return false;
        }

        let tick = self.next_tick();
        let stored = StoredCheckpoint { checkpoint, rendered_objects, last_used: tick };
        let stack = self.entries.entry(key).or_default();
        match norm_slot {
            SlotKind::ReviewHead => {
                stack.review_head = Some(stored);
                self.resident_review_heads = self.resident_review_heads.saturating_add(1);
            }
            SlotKind::Milestone(cutoff) => {
                let pos = stack.rungs.partition_point(|r| r.checkpoint.cutoff_rev < cutoff);
                stack.rungs.insert(pos, stored);
                self.resident_rungs = self.resident_rungs.saturating_add(1);
            }
        }
        self.lru_order.insert(tick, (key, norm_slot));
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.inserts = self.inserts.saturating_add(1);
        true
    }

    fn remove_slot_without_lru(&mut self, key: LayerTileKey, slot: SlotKind) -> bool {
        let Some(stack) = self.entries.get_mut(&key) else {
            return false;
        };
        let removed = match slot {
            SlotKind::ReviewHead => {
                if stack.review_head.take().is_some() {
                    self.used_bytes = self.used_bytes.saturating_sub(CHECKPOINT_RGBA16_BYTES);
                    self.resident_review_heads = self.resident_review_heads.saturating_sub(1);
                    true
                } else {
                    false
                }
            }
            SlotKind::Milestone(cutoff) => {
                if let Some(pos) = stack.rungs.iter().position(|r| r.checkpoint.cutoff_rev == cutoff) {
                    stack.rungs.remove(pos);
                    self.used_bytes = self.used_bytes.saturating_sub(CHECKPOINT_RGBA16_BYTES);
                    self.resident_rungs = self.resident_rungs.saturating_sub(1);
                    true
                } else {
                    false
                }
            }
        };
        if stack.is_empty() {
            self.entries.remove(&key);
        }
        removed
    }

    pub(super) fn remove_review_head(&mut self, scope_gen: u64, key: LayerTileKey) {
        if self.scope_gen != scope_gen {
            return;
        }
        let old_tick = self.entries.get_mut(&key).and_then(|s| s.review_head.take()).map(|old| old.last_used);
        if let Some(tick) = old_tick {
            self.lru_order.remove(&tick);
            self.used_bytes = self.used_bytes.saturating_sub(CHECKPOINT_RGBA16_BYTES);
            self.resident_review_heads = self.resident_review_heads.saturating_sub(1);
            if self.entries.get(&key).is_some_and(TileCheckpointStack::is_empty) {
                self.entries.remove(&key);
            }
        }
    }

    pub(super) fn record_miss(&mut self, scope_gen: u64) {
        if self.scope_gen == scope_gen {
            self.misses = self.misses.saturating_add(1);
        }
    }

    pub(super) fn record_tail_replayed(&mut self, scope_gen: u64, items: usize) {
        if self.scope_gen == scope_gen {
            self.tail_items_replayed = self.tail_items_replayed.saturating_add(items as u64);
        }
    }

    pub(crate) fn record_review_disk_write_skipped(&mut self, scope_gen: u64) {
        if self.scope_gen == scope_gen {
            self.review_disk_writes_skipped = self.review_disk_writes_skipped.saturating_add(1);
        }
    }
}

/// Choose which existing rung in `existing` (`len == MAX_RUNGS_PER_TILE`) to evict when adding
/// `incoming` so the remaining `MAX_RUNGS_PER_TILE` rungs minimize worst-case replay gap across
/// `[0..span_end]`, tie-breaking toward larger minimum spacing and more recent revisions.
fn pick_rung_to_evict(existing: &[StoredCheckpoint], incoming: &BakedLayerCheckpoint) -> usize {
    if existing.is_empty() {
        return 0;
    }
    type RungEvictScore = (usize, std::cmp::Reverse<usize>, [std::cmp::Reverse<u64>; 3]);
    let span_end = existing.iter().map(|r| r.checkpoint.prefix_len).max().unwrap_or(0).max(incoming.prefix_len);
    let mut best_drop = 0usize;
    let mut best_score: Option<RungEvictScore> = None;

    for drop_idx in 0..existing.len() {
        let mut kept: Vec<(usize, u64)> = Vec::with_capacity(existing.len());
        for (i, r) in existing.iter().enumerate() {
            if i != drop_idx {
                kept.push((r.checkpoint.prefix_len, r.checkpoint.cutoff_rev));
            }
        }
        kept.push((incoming.prefix_len, incoming.cutoff_rev));
        kept.sort_unstable();

        let mut prev = 0usize;
        let mut max_gap = 0usize;
        let mut min_gap = usize::MAX;
        for &(len, _) in &kept {
            let g = len.saturating_sub(prev);
            max_gap = max_gap.max(g);
            min_gap = min_gap.min(g);
            prev = len;
        }
        let tail_gap = span_end.saturating_sub(prev);
        max_gap = max_gap.max(tail_gap);

        let r0 = kept.first().map_or(0, |x| x.1);
        let r1 = kept.get(1).map_or(0, |x| x.1);
        let r2 = kept.get(2).map_or(0, |x| x.1);
        let score = (max_gap, std::cmp::Reverse(min_gap), [std::cmp::Reverse(r2), std::cmp::Reverse(r1), std::cmp::Reverse(r0)]);
        if best_score.is_none_or(|b| score < b) {
            best_score = Some(score);
            best_drop = drop_idx;
        }
    }
    best_drop
}

/// Pack premultiplied `[f32; 4]` tile scratch into un-dithered premultiplied `Rgba16Unorm`
/// (`260 * 260 * 4` `u16`s = `540,800` B). Dither is intentionally omitted here and applied
/// once at final `pack_world_layer_tile_rgba8`.
pub fn pack_f32_to_rgba16(pixels: &[[f32; 4]]) -> Vec<u16> {
    let mut out = vec![0u16; CHECKPOINT_RGBA16_LEN];
    for (src, dst) in pixels.iter().take(TILE_PIXELS).zip(out.as_chunks_mut::<4>().0.iter_mut()) {
        let a_f = if src[3].is_finite() { src[3].clamp(0.0, 1.0) } else { 0.0 };
        if a_f <= 0.0 {
            continue;
        }
        let a = (a_f * 65535.0).round() as u16;
        if a == 0 {
            continue;
        }
        let q = |v: f32| -> u16 { if v.is_finite() { ((v.clamp(0.0, 1.0) * 65535.0).round() as u16).min(a) } else { 0 } };
        dst[0] = q(src[0]);
        dst[1] = q(src[1]);
        dst[2] = q(src[2]);
        dst[3] = a;
    }
    out
}

/// Unpack a premultiplied `Rgba16Unorm` checkpoint back into premultiplied `[f32; 4]` scratch.
pub fn unpack_rgba16_to_f32(rgba16: &[u16], out: &mut [[f32; 4]]) {
    const INV_65535: f32 = 1.0 / 65535.0;
    for (src, dst) in rgba16.as_chunks::<4>().0.iter().zip(out.iter_mut()) {
        if src[3] == 0 {
            *dst = [0.0; 4];
        } else {
            *dst = [f32::from(src[0]) * INV_65535, f32::from(src[1]) * INV_65535, f32::from(src[2]) * INV_65535, f32::from(src[3]) * INV_65535];
        }
    }
}

/// Maximum revision covered by a single plan item (`epoch.max_rev` for summaries, `created_rev` otherwise).
#[inline]
pub(super) fn item_max_rev(ckey: ChronologicalKey, item: &PlanItem) -> u64 {
    match item {
        PlanItem::Summary(_, epoch) => ckey.created_rev.max(epoch.max_rev),
        _ => ckey.created_rev,
    }
}

/// Length of the longest leading slice `plan.items[0..len]` containing zero previews,
/// zero `live_brush` overrides, and zero animated/0-frame media (`frames.len() != 1`).
pub(super) fn max_static_checkpointable_len(
    index: &WorldSceneIndex,
    items: &[(ChronologicalKey, PlanItem)],
    live_brush_id: Option<photocraft_scene::StrokeId>,
) -> usize {
    let world = index.world();
    for (idx, (_, item)) in items.iter().enumerate() {
        match item {
            PlanItem::PreviewStroke(_) => return idx,
            PlanItem::DirectStroke(id) if live_brush_id == Some(*id) => return idx,
            PlanItem::DirectMedia(id) => {
                let is_static_single = world.media.get(id).is_some_and(|m| m.media.frames.len() == 1);
                if !is_static_single {
                    return idx;
                }
            }
            PlanItem::DirectStroke(_) | PlanItem::DirectPatch(_) | PlanItem::Summary(_, _) => {}
        }
    }
    items.len()
}

/// Compute an airtight `blake3` fingerprint over `(KCHK01_TAG, tile, layer, cutoff_rev, prefix_len,
/// items[0..prefix_len])` matching every input that affects rendered pixels of `0..prefix_len`.
pub(super) fn compute_prefix_fingerprint(
    index: &WorldSceneIndex,
    key: LayerTileKey,
    prefix_items: &[(ChronologicalKey, PlanItem)],
    cutoff_rev: u64,
) -> [u8; 32] {
    let world = index.world();
    let mut h = blake3::Hasher::new();
    h.update(KCHK01_TAG);
    h.update(world.canvas.as_str().as_bytes());
    h.update(&[key.layer, key.tile.lod]);
    h.update(&key.tile.tx.to_le_bytes());
    h.update(&key.tile.ty.to_le_bytes());
    h.update(&TILE_PHYSICAL.to_le_bytes());
    h.update(&cutoff_rev.to_le_bytes());
    h.update(&(prefix_items.len() as u64).to_le_bytes());

    for (ckey, item) in prefix_items {
        h.update(&ckey.created_rev.to_le_bytes());
        h.update(&[ckey.kind_rank]);
        match ckey.device {
            Some(dev) => {
                h.update(&[1u8]);
                h.update(dev.as_str().as_bytes());
            }
            None => {
                h.update(&[0u8]);
            }
        }
        h.update(&ckey.object_id);

        match item {
            PlanItem::DirectStroke(id) => {
                h.update(&[1u8]);
                h.update(id.as_str().as_bytes());
                if let Some(shared) = world.strokes.get(id) {
                    let s = &shared.stroke;
                    h.update(&[1u8, s.layer, u8::from(s.erase), u8::from(s.preserve_alpha), s.anchor.depth]);
                    h.update(&s.anchor.x.0.to_le_bytes());
                    h.update(&s.anchor.y.0.to_le_bytes());
                    h.update(&s.width.to_bits().to_le_bytes());
                    for ch in s.color.rgba {
                        h.update(&ch.to_bits().to_le_bytes());
                    }
                    h.update(&(s.points.len() as u64).to_le_bytes());
                    if let Some(first) = s.points.first() {
                        h.update(&first[0].to_bits().to_le_bytes());
                        h.update(&first[1].to_bits().to_le_bytes());
                    }
                    if let Some(last) = s.points.last() {
                        h.update(&last[0].to_bits().to_le_bytes());
                        h.update(&last[1].to_bits().to_le_bytes());
                    }
                    match s.brush.as_deref() {
                        Some(b) => {
                            h.update(&[1u8, b.mode as u8, u8::from(b.behind), u8::from(b.aliased)]);
                            h.update(&b.opacity.to_bits().to_le_bytes());
                            h.update(&b.flow.to_bits().to_le_bytes());
                            h.update(&b.seed.to_le_bytes());
                        }
                        None => {
                            h.update(&[0u8]);
                        }
                    }
                } else {
                    h.update(&[0u8]);
                }
            }
            PlanItem::DirectMedia(id) => {
                h.update(&[2u8]);
                h.update(id.as_str().as_bytes());
                if let Some(shared) = world.media.get(id) {
                    let m = &shared.media;
                    h.update(&[1u8, m.layer, u8::from(m.preserve_alpha), m.anchor.depth]);
                    h.update(&m.anchor.x.0.to_le_bytes());
                    h.update(&m.anchor.y.0.to_le_bytes());
                    h.update(&m.offset[0].to_bits().to_le_bytes());
                    h.update(&m.offset[1].to_bits().to_le_bytes());
                    h.update(&m.width.to_bits().to_le_bytes());
                    h.update(&m.height.to_bits().to_le_bytes());
                    h.update(&(m.frames.len() as u64).to_le_bytes());
                    if let Some(f0) = m.frames.first() {
                        h.update(f0.hash.as_str().as_bytes());
                        h.update(&f0.width.to_le_bytes());
                        h.update(&f0.height.to_le_bytes());
                    }
                } else {
                    h.update(&[0u8]);
                }
            }
            PlanItem::DirectPatch(id) => {
                h.update(&[4u8]);
                h.update(id.as_str().as_bytes());
                if let Some(shared) = world.patches.get(id) {
                    let p = &shared.patch;
                    h.update(&[1u8, p.layer, u8::from(p.preserve_alpha), p.anchor.depth]);
                    h.update(&p.anchor.x.0.to_le_bytes());
                    h.update(&p.anchor.y.0.to_le_bytes());
                    h.update(&p.offset[0].to_bits().to_le_bytes());
                    h.update(&p.offset[1].to_bits().to_le_bytes());
                    h.update(&p.width.to_bits().to_le_bytes());
                    h.update(&p.height.to_bits().to_le_bytes());
                    h.update(&p.pixel_w.to_le_bytes());
                    h.update(&p.pixel_h.to_le_bytes());
                    match &p.kind {
                        PatchKind::Fill { color, mask_asset, .. } => {
                            h.update(&[1u8]);
                            for ch in color.rgba {
                                h.update(&ch.to_bits().to_le_bytes());
                            }
                            h.update(mask_asset.as_str().as_bytes());
                        }
                        PatchKind::Blend { asset, mask_asset, .. } => {
                            h.update(&[2u8]);
                            h.update(asset.as_str().as_bytes());
                            h.update(mask_asset.as_str().as_bytes());
                        }
                    }
                } else {
                    h.update(&[0u8]);
                }
            }
            PlanItem::Summary(skey, epoch) => {
                h.update(&[3u8, skey.level, epoch.layer]);
                h.update(&skey.cx.to_le_bytes());
                h.update(&skey.cy.to_le_bytes());
                h.update(&epoch.min_rev.to_le_bytes());
                h.update(&epoch.max_rev.to_le_bytes());
                h.update(&epoch.object_count.to_le_bytes());
                h.update(&(epoch.cells.len() as u64).to_le_bytes());
                for &(sub_idx, px) in &epoch.cells {
                    h.update(&[sub_idx]);
                    for ch in px {
                        h.update(&ch.to_bits().to_le_bytes());
                    }
                }
            }
            PlanItem::PreviewStroke(pidx) => {
                h.update(&[5u8]);
                h.update(&(*pidx as u64).to_le_bytes());
            }
        }
    }
    *h.finalize().as_bytes()
}

/// Planned snapshot breakpoints `(prefix_len, slot_kind, cutoff_rev)` sorted ascending by `prefix_len`.
pub(super) struct SnapshotTarget {
    pub(super) prefix_len: usize,
    pub(super) slot: SlotKind,
    pub(super) cutoff_rev: u64,
}

/// Choose eligible checkpoint snapshot targets in `(start_idx..=static_len]` for one compose pass.
pub(super) fn plan_snapshot_targets(
    items: &[(ChronologicalKey, PlanItem)],
    static_len: usize,
    prefix_max_revs: &[u64],
    start_idx: usize,
    matched_any: bool,
    is_review: bool,
    target_rev: u64,
) -> Vec<SnapshotTarget> {
    let mut targets: Vec<SnapshotTarget> = Vec::with_capacity(MAX_RUNGS_PER_TILE + 1);
    if static_len == 0 {
        return targets;
    }

    let is_clean_boundary = |len: usize| -> Option<u64> {
        if len == 0 || len > static_len {
            return None;
        }
        let cutoff = *prefix_max_revs.get(len - 1)?;
        if len < items.len() {
            let next_rev = items.get(len)?.0.created_rev;
            if cutoff >= next_rev {
                return None;
            }
        }
        Some(cutoff)
    };

    let find_clean_at_or_below = |desired: usize, min_len: usize| -> Option<(usize, u64)> {
        if desired < min_len {
            return None;
        }
        let mut len = desired.min(static_len);
        while len >= min_len {
            if let Some(cutoff) = is_clean_boundary(len) {
                return Some((len, cutoff));
            }
            if len == min_len {
                break;
            }
            len -= 1;
        }
        None
    };

    let push_milestone = |targets: &mut Vec<SnapshotTarget>, len: usize, cutoff: u64| {
        if !targets.iter().any(|t| t.prefix_len == len && matches!(t.slot, SlotKind::Milestone(_))) {
            targets.push(SnapshotTarget { prefix_len: len, slot: SlotKind::Milestone(cutoff), cutoff_rev: cutoff });
        }
    };

    if is_review {
        // Promote milestone rungs every `CHECKPOINT_STRIDE` items so backward scrubs get hits.
        if static_len >= CHECKPOINT_MIN_ITEMS {
            let latest_desired = (static_len / CHECKPOINT_STRIDE).saturating_mul(CHECKPOINT_STRIDE);
            if latest_desired > start_idx {
                let min_len = start_idx.saturating_add(1).max(CHECKPOINT_MIN_ITEMS);
                if let Some((latest_len, latest_cutoff)) = find_clean_at_or_below(latest_desired, min_len) {
                    if start_idx == 0 && latest_len >= 3 * CHECKPOINT_STRIDE {
                        let t1 = ((latest_len / 3) / CHECKPOINT_STRIDE).max(1) * CHECKPOINT_STRIDE;
                        let t2 = (((latest_len * 2) / 3) / CHECKPOINT_STRIDE).max(2) * CHECKPOINT_STRIDE;
                        if let Some((l1, c1)) = find_clean_at_or_below(t1, CHECKPOINT_MIN_ITEMS)
                            && l1 < latest_len
                        {
                            push_milestone(&mut targets, l1, c1);
                            if let Some((l2, c2)) = find_clean_at_or_below(t2, l1.saturating_add(1))
                                && l2 < latest_len
                            {
                                push_milestone(&mut targets, l2, c2);
                            }
                        }
                    } else if start_idx == 0
                        && latest_len >= 2 * CHECKPOINT_STRIDE
                        && let Some((l1, c1)) = find_clean_at_or_below(CHECKPOINT_STRIDE, CHECKPOINT_MIN_ITEMS)
                        && l1 < latest_len
                    {
                        push_milestone(&mut targets, l1, c1);
                    }
                    push_milestone(&mut targets, latest_len, latest_cutoff);
                }
            }
        }
        // Always save/update `review_head` at `target_rev` when all items on this tile are static
        // and no summary straddles `target_rev`.
        if static_len == items.len()
            && let Some(max_rev) = is_clean_boundary(static_len)
            && max_rev <= target_rev
        {
            targets.push(SnapshotTarget { prefix_len: static_len, slot: SlotKind::ReviewHead, cutoff_rev: target_rev });
        }
    } else if static_len >= CHECKPOINT_MIN_ITEMS {
        let tail_static = static_len.saturating_sub(start_idx);
        if !matched_any || tail_static >= CHECKPOINT_STRIDE {
            let latest_desired = (static_len / CHECKPOINT_STRIDE).saturating_mul(CHECKPOINT_STRIDE);
            let min_len = start_idx.saturating_add(1).max(CHECKPOINT_MIN_ITEMS);
            if let Some((latest_len, latest_cutoff)) = find_clean_at_or_below(latest_desired, min_len) {
                if start_idx == 0 && latest_len >= 3 * CHECKPOINT_STRIDE {
                    let t1 = ((latest_len / 3) / CHECKPOINT_STRIDE).max(1) * CHECKPOINT_STRIDE;
                    let t2 = (((latest_len * 2) / 3) / CHECKPOINT_STRIDE).max(2) * CHECKPOINT_STRIDE;
                    if let Some((l1, c1)) = find_clean_at_or_below(t1, CHECKPOINT_MIN_ITEMS)
                        && l1 < latest_len
                    {
                        push_milestone(&mut targets, l1, c1);
                        if let Some((l2, c2)) = find_clean_at_or_below(t2, l1.saturating_add(1))
                            && l2 < latest_len
                        {
                            push_milestone(&mut targets, l2, c2);
                        }
                    }
                } else if start_idx == 0
                    && latest_len >= 2 * CHECKPOINT_STRIDE
                    && let Some((l1, c1)) = find_clean_at_or_below(CHECKPOINT_STRIDE, CHECKPOINT_MIN_ITEMS)
                    && l1 < latest_len
                {
                    push_milestone(&mut targets, l1, c1);
                }
                push_milestone(&mut targets, latest_len, latest_cutoff);
            }
        }
    }

    targets.sort_by_key(|t| (t.prefix_len, matches!(t.slot, SlotKind::ReviewHead)));
    targets
}
