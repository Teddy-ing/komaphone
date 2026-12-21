use super::super::index::{ChronologicalKey, SceneObject, WorldSceneIndex};
use super::{BAND_BYTES, LayerPlan, PlanItem, TileComposeParams, TilePlan};
use photocraft_scene::LAYER_COUNT;
use photocraft_scene::spatial::TileKey;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

pub struct DynamicSplitCache {
    max_bytes: usize,
    used_bytes: usize,
    entries: BTreeMap<SplitBandKey, Arc<Vec<[f32; 4]>>>,
    latest_anim: BTreeMap<(u64, TileKey, [u8; 32]), SplitBandKey>,
    order: VecDeque<SplitBandKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SplitBandKey {
    pub(super) scope_gen: u64,
    pub(super) tile: TileKey,
    pub(super) band_hash: [u8; 32],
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

    pub(super) fn get(&mut self, key: &SplitBandKey) -> Option<Arc<Vec<[f32; 4]>>> {
        let hit = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        Some(hit)
    }

    pub(super) fn get_latest_anim(&mut self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> Option<Arc<Vec<[f32; 4]>>> {
        let key = self.latest_anim.get(&(scope_gen, tile, static_sig)).cloned()?;
        self.get(&key)
    }

    pub(super) fn insert(&mut self, key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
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
                self.latest_anim.retain(|_, k| *k != oldest);
            }
        }
        if self.used_bytes.saturating_add(BAND_BYTES) <= self.max_bytes {
            self.entries.insert(key.clone(), buf);
            self.order.push_back(key);
            self.used_bytes = self.used_bytes.saturating_add(BAND_BYTES);
        }
    }

    pub(super) fn insert_anim_accepted(&mut self, static_sig: [u8; 32], key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        let lookup = (key.scope_gen, key.tile, static_sig);
        self.insert(key.clone(), buf);
        if self.entries.contains_key(&key) {
            self.latest_anim.insert(lookup, key);
        }
    }
}

pub(super) enum SplitCacheRef<'a> {
    Direct(&'a mut DynamicSplitCache),
    Shared(&'a std::sync::Mutex<DynamicSplitCache>),
}

impl SplitCacheRef<'_> {
    pub(super) fn get(&mut self, key: &SplitBandKey) -> Option<Arc<Vec<[f32; 4]>>> {
        match self {
            SplitCacheRef::Direct(c) => c.get(key),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(key),
        }
    }

    pub(super) fn get_latest_anim(&mut self, scope_gen: u64, tile: TileKey, static_sig: [u8; 32]) -> Option<Arc<Vec<[f32; 4]>>> {
        match self {
            SplitCacheRef::Direct(c) => c.get_latest_anim(scope_gen, tile, static_sig),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_latest_anim(scope_gen, tile, static_sig),
        }
    }

    pub(super) fn insert(&mut self, key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        match self {
            SplitCacheRef::Direct(c) => c.insert(key, buf),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(key, buf),
        }
    }

    pub(super) fn insert_anim_accepted(&mut self, static_sig: [u8; 32], key: SplitBandKey, buf: Arc<Vec<[f32; 4]>>) {
        match self {
            SplitCacheRef::Direct(c) => c.insert_anim_accepted(static_sig, key, buf),
            SplitCacheRef::Shared(m) => m.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert_anim_accepted(static_sig, key, buf),
        }
    }
}
fn probe_layer_prefix(
    params: &TileComposeParams<'_>,
    layer_id: u8,
    lp: &LayerPlan,
    cache: &mut DynamicSplitCache,
    mut pin: Option<&mut DynamicSplitCache>,
) -> bool {
    let accepted_end = lp.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let accepted_items = lp.items.get(..accepted_end).unwrap_or_default();
    if accepted_items.is_empty() {
        return true;
    }
    if lp.earliest_anim_rev.is_some() {
        let exact_key = SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_accepted_anim(params.index, layer_id, accepted_items, params.elapsed_ms),
        };
        if let Some(buf) = cache.get(&exact_key) {
            if let Some(dst) = pin.as_mut() {
                dst.insert(exact_key, buf);
            }
            return true;
        }
        let static_sig = hash_layer_accepted_static_sig(params.index, layer_id, accepted_items);
        if let Some(buf) = cache.get_latest_anim(params.scope_gen, params.tile, static_sig) {
            if let Some(dst) = pin.as_mut() {
                let anim_key = cache.latest_anim.get(&(params.scope_gen, params.tile, static_sig)).cloned().unwrap_or(exact_key);
                dst.insert_anim_accepted(static_sig, anim_key, buf);
            }
            return true;
        }
        return false;
    }
    let key0 = SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_layer_static_run(params.index, layer_id, 0, accepted_items) };
    if let Some(buf) = cache.get(&key0) {
        if let Some(dst) = pin.as_mut() {
            dst.insert(key0, buf);
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
pub(super) fn is_layer_prefix_warm(params: &TileComposeParams<'_>, layer_id: u8, lp: &LayerPlan, cache: &mut DynamicSplitCache) -> bool {
    probe_layer_prefix(params, layer_id, lp, cache, None)
}

fn probe_band_group(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    band_tag: &[u8],
    layers: &[u8],
    cache: &mut DynamicSplitCache,
    mut pin: Option<&mut DynamicSplitCache>,
) -> bool {
    if layers.is_empty() {
        return true;
    }
    if layers.iter().any(|&l| plan.layers[usize::from(l)].has_preview) {
        let mut all_warm = true;
        for &l in layers {
            if !probe_layer_prefix(params, l, &plan.layers[usize::from(l)], cache, pin.as_deref_mut()) {
                all_warm = false;
            }
        }
        return all_warm;
    }
    let has_anim = layers.iter().any(|&l| plan.layers[usize::from(l)].earliest_anim_rev.is_some());
    if has_anim {
        let exact_key = SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, Some(params.elapsed_ms)),
        };
        if let Some(buf) = cache.get(&exact_key) {
            if let Some(dst) = pin.as_mut() {
                dst.insert(exact_key, buf);
            }
            return true;
        }
        let static_sig = hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, None);
        if let Some(buf) = cache.get_latest_anim(params.scope_gen, params.tile, static_sig) {
            if let Some(dst) = pin.as_mut() {
                let anim_key = cache.latest_anim.get(&(params.scope_gen, params.tile, static_sig)).cloned().unwrap_or(exact_key);
                dst.insert_anim_accepted(static_sig, anim_key, buf);
            }
            return true;
        }
        false
    } else {
        let key = SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, None),
        };
        if let Some(buf) = cache.get(&key) {
            if let Some(dst) = pin.as_mut() {
                dst.insert(key, buf);
            }
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
pub(super) fn is_band_group_warm(params: &TileComposeParams<'_>, plan: &TilePlan, band_tag: &[u8], layers: &[u8], cache: &mut DynamicSplitCache) -> bool {
    probe_band_group(params, plan, band_tag, layers, cache, None)
}

/// Probe and LRU-refresh every warm split band required for `(params, plan, focus_layer)`.
/// When all required bands are resident, returns a pinned local snapshot holding only `Arc`
/// clones so the caller can release the shared cache mutex with zero TOCTOU eviction race.
pub(super) fn take_warm_split_snapshot(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    focus_layer: Option<u8>,
    cache: &mut DynamicSplitCache,
) -> Option<DynamicSplitCache> {
    let mut snapshot = DynamicSplitCache::new(usize::MAX);
    let mut all_warm = true;
    let Some(focus) = focus_layer else {
        for &l in &plan.active_order {
            if !probe_layer_prefix(params, l, &plan.layers[usize::from(l)], cache, Some(&mut snapshot)) {
                all_warm = false;
            }
        }
        return all_warm.then_some(snapshot);
    };
    let world = params.index.world();
    let (below, above) = split_order_around(&plan.active_order, &world.layer_order, focus);
    if !probe_band_group(params, plan, b"below-band-v2:", &below, cache, Some(&mut snapshot)) {
        all_warm = false;
    }
    let above_all_normal = above.iter().all(|&l| world.layers.get(usize::from(l)).is_none_or(|layer| layer.blend_mode.is_normal()));
    if above_all_normal {
        if !probe_band_group(params, plan, b"above-band-v2:", &above, cache, Some(&mut snapshot)) {
            all_warm = false;
        }
    } else {
        for &l in &above {
            if !probe_layer_prefix(params, l, &plan.layers[usize::from(l)], cache, Some(&mut snapshot)) {
                all_warm = false;
            }
        }
    }
    if usize::from(focus) < LAYER_COUNT && !probe_layer_prefix(params, focus, &plan.layers[usize::from(focus)], cache, Some(&mut snapshot)) {
        all_warm = false;
    }
    all_warm.then_some(snapshot)
}

#[cfg(test)]
pub(super) fn all_required_split_bands_warm(params: &TileComposeParams<'_>, plan: &TilePlan, focus_layer: Option<u8>, cache: &mut DynamicSplitCache) -> bool {
    let Some(focus) = focus_layer else {
        let mut all_warm = true;
        for &l in &plan.active_order {
            if !is_layer_prefix_warm(params, l, &plan.layers[usize::from(l)], cache) {
                all_warm = false;
            }
        }
        return all_warm;
    };
    let world = params.index.world();
    let (below, above) = split_order_around(&plan.active_order, &world.layer_order, focus);
    let below_warm = is_band_group_warm(params, plan, b"below-band-v2:", &below, cache);
    let above_all_normal = above.iter().all(|&l| world.layers.get(usize::from(l)).is_none_or(|layer| layer.blend_mode.is_normal()));
    let above_warm = if above_all_normal {
        is_band_group_warm(params, plan, b"above-band-v2:", &above, cache)
    } else {
        let mut warm = true;
        for &l in &above {
            if !is_layer_prefix_warm(params, l, &plan.layers[usize::from(l)], cache) {
                warm = false;
            }
        }
        warm
    };
    let focus_warm = if usize::from(focus) < LAYER_COUNT { is_layer_prefix_warm(params, focus, &plan.layers[usize::from(focus)], cache) } else { true };
    below_warm && above_warm && focus_warm
}

pub(super) fn split_order_around(active_order: &[u8], full_order: &[u8; LAYER_COUNT], focus: u8) -> (Vec<u8>, Vec<u8>) {
    let focus_rank = full_order.iter().position(|&l| l == focus).unwrap_or(LAYER_COUNT);
    let mut below = Vec::new();
    let mut above = Vec::new();
    for &l in active_order {
        if l == focus {
            continue;
        }
        let r = full_order.iter().position(|&x| x == l).unwrap_or(0);
        if r < focus_rank {
            below.push(l);
        } else {
            above.push(l);
        }
    }
    (below, above)
}

pub(super) fn hash_layer_group(
    index: &WorldSceneIndex,
    band_tag: &[u8],
    hidden_layers: u8,
    plan: &TilePlan,
    layers: &[u8],
    elapsed_ms: Option<u64>,
) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(band_tag);
    h.update(&[hidden_layers, layers.len() as u8]);
    let world = index.world();
    for &l in layers {
        let layer_meta = world.layers.get(usize::from(l));
        let op = layer_meta.map_or(1.0, |layer| layer.opacity);
        let blend_u8 = layer_meta.map_or(0, |layer| layer.blend_mode.as_u8());
        h.update(&[l, blend_u8]);
        h.update(&op.to_bits().to_le_bytes());
        let lp = &plan.layers[usize::from(l)];
        let accepted_end = lp.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
        let accepted = lp.items.get(..accepted_end).unwrap_or_default();
        hash_items_metadata(&mut h, index, accepted);
        if let Some(ms) = elapsed_ms {
            for (_, item) in accepted {
                if let PlanItem::DirectMedia(id) = item
                    && let Some(shared) = world.media.get(id)
                    && shared.media.frames.len() > 1
                {
                    h.update(id.as_str().as_bytes());
                    let frame_idx = shared.media.frame_at(ms).map_or(usize::MAX, |(idx, _)| idx);
                    h.update(&(frame_idx as u64).to_le_bytes());
                }
            }
        }
    }
    *h.finalize().as_bytes()
}

pub(super) fn hash_layer_accepted_static_sig(index: &WorldSceneIndex, layer_id: u8, accepted_items: &[(ChronologicalKey, PlanItem)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"dyn-layer-accepted-static-v3:");
    h.update(&[layer_id]);
    hash_items_metadata(&mut h, index, accepted_items);
    *h.finalize().as_bytes()
}

pub(super) fn hash_layer_accepted_anim(index: &WorldSceneIndex, layer_id: u8, accepted_items: &[(ChronologicalKey, PlanItem)], elapsed_ms: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"dyn-layer-accepted-anim-v3:");
    h.update(&[layer_id]);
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
pub(super) fn hash_items_metadata(h: &mut blake3::Hasher, index: &WorldSceneIndex, run: &[(ChronologicalKey, PlanItem)]) {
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
            PlanItem::DirectPatch(id) => {
                h.update(&[5u8]);
                h.update(id.as_str().as_bytes());
                let changed_rev = index.entry(SceneObject::Patch(*id)).map_or(0, |e| e.changed_rev);
                h.update(&changed_rev.to_le_bytes());
            }
            PlanItem::Summary(skey, epoch) => {
                h.update(&[3u8, epoch.layer, skey.level]);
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

pub(super) fn hash_layer_static_run(index: &WorldSceneIndex, layer_id: u8, band_index: u32, run: &[(ChronologicalKey, PlanItem)]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(b"static-layer-run-v3:");
    h.update(&[layer_id]);
    h.update(&band_index.to_le_bytes());
    hash_items_metadata(&mut h, index, run);
    *h.finalize().as_bytes()
}
