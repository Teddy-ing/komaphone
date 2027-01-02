//! Per-layer paged `Texture2DArray` tile atlas (`TRL-07` / `TRL-09-A`).
//!
//! Stores per-layer `260×260` (`TILE_PHYSICAL`) premultiplied RGBA8 tiles inside
//! `8×8` (`2080×2080`, `64` tiles/page) or downlevel `7×7` (`1820×1820`, `49`
//! tiles/page) pages of a single `Texture2DArray` (`P <= 16` slices), with lazy
//! page growth (`4->8->12->16` desktop, `2->4` conservative), one-time transparent
//! slice clears (Intel Iris Xe DX12 `#3552` mitigation), sparse empty-tile
//! tracking, and 7-tier LRU eviction.

use std::collections::BTreeMap;
use std::ops::Range;

use eframe::wgpu;
use photocraft_engine::scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey};

use super::Result;
use super::geometry::{ALIGNED_ROW_BYTES, pad_tile_rows};

pub(crate) const STANDARD_PAGE_GRID: u32 = 8;
pub(crate) const DOWNLEVEL_PAGE_GRID: u32 = 7;

pub(crate) const DESKTOP_INITIAL_PAGES: u32 = 4;
pub(crate) const DESKTOP_MAX_PAGES: u32 = 16;
pub(crate) const CONSERVATIVE_INITIAL_PAGES: u32 = 2;
pub(crate) const CONSERVATIVE_MAX_PAGES: u32 = 4;

pub(crate) const OVERVIEW_PIN_CAP_DESKTOP: usize = 128;
pub(crate) const OVERVIEW_PIN_CAP_CONSERVATIVE: usize = 16;

const RESERVED_FALLBACK_DESKTOP: usize = 128;
const RESERVED_DYNAMIC_DESKTOP: usize = 48;
const RESERVED_FALLBACK_CONSERVATIVE: usize = 24;
const RESERVED_DYNAMIC_CONSERVATIVE: usize = 16;

/// Defensive cap on sparse empty-tile entries so unbounded panning in empty space
/// cannot grow host memory without bound.
const MAX_EMPTY_TILE_ENTRIES: usize = 32_768;

/// Geometry of a single 2D atlas page inside the `Texture2DArray`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageLayout {
    /// Tiles along one edge of a page (`8` standard, `7` downlevel).
    pub page_grid: u32,
    /// Total tile slots per page (`64` standard, `49` downlevel).
    pub tiles_per_page: u32,
    /// Pixel width and height of each page (`2080` standard, `1820` downlevel).
    pub page_side: u32,
}

impl PageLayout {
    pub const fn new(page_grid: u32) -> Self {
        let grid = if page_grid >= STANDARD_PAGE_GRID { STANDARD_PAGE_GRID } else { DOWNLEVEL_PAGE_GRID };
        Self { page_grid: grid, tiles_per_page: grid * grid, page_side: grid * TILE_PHYSICAL }
    }

    pub const fn standard() -> Self {
        Self::new(STANDARD_PAGE_GRID)
    }

    pub const fn downlevel() -> Self {
        Self::new(DOWNLEVEL_PAGE_GRID)
    }

    /// Select `8×8 = 2080×2080` when the adapter supports `max_texture_dimension_2d >= 2080`,
    /// otherwise `7×7 = 1820×1820` (`<= 2048` WebGL2/downlevel minimum).
    pub const fn for_max_texture_dimension_2d(max_2d: u32) -> Self {
        if max_2d >= STANDARD_PAGE_GRID * TILE_PHYSICAL { Self::standard() } else { Self::downlevel() }
    }

    /// Map a linear slot index into its `(slice, col, row, origin_x, origin_y)` address.
    #[inline]
    pub const fn slot_address(self, slot: u32) -> SlotAddress {
        let slice = slot / self.tiles_per_page;
        let rem = slot % self.tiles_per_page;
        let col = rem % self.page_grid;
        let row = rem / self.page_grid;
        SlotAddress { slot, slice, col, row, origin_x: col * TILE_PHYSICAL, origin_y: row * TILE_PHYSICAL }
    }

    /// Map tile-local UVs `[u0, v0, u1, v1]` in `[0, 1]` of a `260×260` physical tile
    /// into normalized UVs inside the `page_side × page_side` atlas page.
    #[inline]
    pub fn atlas_uv(self, slot: u32, local_uv: [f32; 4]) -> [f32; 4] {
        let addr = self.slot_address(slot);
        let inv = 1.0 / f64::from(self.page_grid);
        let col = f64::from(addr.col);
        let row = f64::from(addr.row);
        [
            ((col + f64::from(local_uv[0])) * inv) as f32,
            ((row + f64::from(local_uv[1])) * inv) as f32,
            ((col + f64::from(local_uv[2])) * inv) as f32,
            ((row + f64::from(local_uv[3])) * inv) as f32,
        ]
    }

    /// Atlas UVs covering the full `256×256` logical interior (`[2/260, 258/260]`) of `slot`.
    #[inline]
    pub fn full_logical_atlas_uv(self, slot: u32) -> [f32; 4] {
        let u0 = TILE_APRON as f32 / TILE_PHYSICAL as f32;
        let u1 = (TILE_APRON + TILE_LOGICAL) as f32 / TILE_PHYSICAL as f32;
        self.atlas_uv(slot, [u0, u0, u1, u1])
    }

    /// Total uncompressed RGBA8 VRAM bytes occupied by `pages` atlas slices.
    #[inline]
    pub const fn bytes_for_pages(self, pages: u32) -> u64 {
        (self.page_side as u64) * (self.page_side as u64) * 4 * (pages as u64)
    }
}

/// Physical location of one `260×260` tile inside the paged `Texture2DArray`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotAddress {
    pub slot: u32,
    pub slice: u32,
    pub col: u32,
    pub row: u32,
    pub origin_x: u32,
    pub origin_y: u32,
}

/// Page-growth and partition reservation policy for [`PerLayerTileAtlas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AtlasConfig {
    pub layout: PageLayout,
    pub initial_pages: u32,
    pub max_pages: u32,
    pub growth_steps: [u32; 4],
    pub growth_step_count: usize,
    pub reserved_fallback_slots: usize,
    pub reserved_dynamic_slots: usize,
    pub overview_pin_cap: usize,
    pub conservative: bool,
}

impl AtlasConfig {
    #[cfg(test)]
    pub fn desktop(max_texture_2d: u32, max_array_layers: u32) -> Self {
        Self::for_limits(false, max_texture_2d, max_array_layers)
    }

    #[cfg(test)]
    pub fn conservative(max_texture_2d: u32, max_array_layers: u32) -> Self {
        Self::for_limits(true, max_texture_2d, max_array_layers)
    }

    pub fn for_limits(conservative: bool, max_texture_2d: u32, max_array_layers: u32) -> Self {
        let layout = PageLayout::for_max_texture_dimension_2d(max_texture_2d);
        let layer_cap = max_array_layers.max(1);
        if conservative {
            let initial = CONSERVATIVE_INITIAL_PAGES.min(layer_cap).max(1);
            let max_p = CONSERVATIVE_MAX_PAGES.min(layer_cap).max(initial);
            let steps = [initial, max_p, max_p, max_p];
            let count = if max_p > initial { 2 } else { 1 };
            Self {
                layout,
                initial_pages: initial,
                max_pages: max_p,
                growth_steps: steps,
                growth_step_count: count,
                reserved_fallback_slots: RESERVED_FALLBACK_CONSERVATIVE,
                reserved_dynamic_slots: RESERVED_DYNAMIC_CONSERVATIVE,
                overview_pin_cap: OVERVIEW_PIN_CAP_CONSERVATIVE,
                conservative: true,
            }
        } else {
            let initial = DESKTOP_INITIAL_PAGES.min(layer_cap).max(1);
            let step8 = 8u32.min(layer_cap).max(initial);
            let step12 = 12u32.min(layer_cap).max(step8);
            let max_p = DESKTOP_MAX_PAGES.min(layer_cap).max(step12);
            let mut steps = [0u32; 4];
            let mut count = 0usize;
            for candidate in [initial, step8, step12, max_p] {
                if count == 0 || steps.get(count - 1).is_some_and(|&prev| prev < candidate) {
                    if let Some(slot) = steps.get_mut(count) {
                        *slot = candidate;
                    }
                    count += 1;
                }
            }
            Self {
                layout,
                initial_pages: initial,
                max_pages: max_p,
                growth_steps: steps,
                growth_step_count: count,
                reserved_fallback_slots: RESERVED_FALLBACK_DESKTOP,
                reserved_dynamic_slots: RESERVED_DYNAMIC_DESKTOP,
                overview_pin_cap: OVERVIEW_PIN_CAP_DESKTOP,
                conservative: false,
            }
        }
    }

    /// Next lazy page-growth step strictly greater than `current_pages`, if any.
    pub fn next_page_count(&self, current_pages: u32) -> Option<u32> {
        self.growth_steps.get(..self.growth_step_count)?.iter().copied().find(|&p| p > current_pages && p <= self.max_pages)
    }
}

/// Unique key of a resident tile slot inside [`PerLayerTileAtlas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LayerTileSlotKey {
    pub layer_id: u8,
    pub tile: TileKey,
    pub dynamic: bool,
}

/// Provenance of the pixels stored in an atlas slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotOrigin {
    /// Rasterized directly on the CPU worker pool for `(layer_id, tile)`.
    CpuStatic,
    /// Rasterized directly on the GPU compute pipeline (`TRL-09-B`) for `(layer_id, tile)`.
    GpuStatic,
    /// Synthesized on the GPU from 4 valid/empty/untouched dyadic children.
    CompleteMip { mip_depth: u8 },
    /// Synthesized on the GPU with 1..=3 valid/empty children; missing quadrants need CPU backfill.
    PartialMip { valid_mask: u8, mip_depth: u8 },
    /// Live local/peer stroke or blend preview overlay slot.
    Dynamic,
    /// Retained live-stroke handoff slot kept until static tiles catch up.
    PostCommitHandoff,
}

impl SlotOrigin {
    /// Returns `true` for directly rasterized static tiles (`CpuStatic` or `GpuStatic`).
    #[inline]
    pub(crate) const fn is_direct_static(self) -> bool {
        matches!(self, Self::CpuStatic | Self::GpuStatic)
    }
}

/// Eviction partition class of an atlas slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayerSlotKind {
    Static,
    CoarseFallback,
    Dynamic,
}

/// Metadata tracked for each resident slot in [`PerLayerTileAtlas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LayerSlotMeta {
    pub key: LayerTileSlotKey,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub origin: SlotOrigin,
    pub pending_assets: usize,
    pub assets_gen: u64,
    pub last_frame: u64,
    pub kind: LayerSlotKind,
    pub dynamic_sig: u64,
    pub provisional: bool,
    pub erase_provisional: bool,
    pub pinned_overview: bool,
}

/// Parameters required to allocate or update a slot in [`PerLayerTileAtlas`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotAllocRequest {
    pub key: LayerTileSlotKey,
    pub kind: LayerSlotKind,
    pub origin: SlotOrigin,
    pub validated_seq: u64,
    pub scope_gen: u64,
    pub frame: u64,
    pub hidden_layers_mask: u8,
}

/// Outcome of [`PerLayerTileAtlas::allocate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AllocOutcome {
    /// Slot is ready to write/use immediately.
    Ready(u32),
    /// All current pages are occupied and lazy growth to `target_pages` is available.
    NeedsGrow { target_pages: u32 },
    /// Atlas is at `max_pages` and every slot is pinned to the current `frame`.
    Full,
}

/// Sparse occupancy status of `(layer_id, tile)`.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TilePresence {
    Resident(u32),
    Empty { validated_seq: u64 },
    Missing,
}

/// CPU-side slot metadata, sparse empty cache, lazy page growth state, and 7-tier LRU
/// eviction manager for the per-layer paged `Texture2DArray`.
pub(crate) struct PerLayerTileAtlas {
    config: AtlasConfig,
    scope_gen: u64,
    current_pages: u32,
    pinned_overview_cap: usize,
    active_populated_layers: usize,
    current_frame: u64,
    slots: Vec<Option<LayerSlotMeta>>,
    lookup: BTreeMap<LayerTileSlotKey, u32>,
    resident_lod_counts: BTreeMap<(u64, u8, u8), usize>,
    deferred_free: BTreeMap<u32, u64>,
    empty_tiles: BTreeMap<(u8, TileKey), u64>,
}

impl PerLayerTileAtlas {
    pub fn new(config: AtlasConfig, scope_gen: u64) -> Self {
        let cap = (config.initial_pages as usize).saturating_mul(config.layout.tiles_per_page as usize);
        Self {
            config,
            scope_gen,
            current_pages: config.initial_pages,
            pinned_overview_cap: config.overview_pin_cap,
            active_populated_layers: 1,
            current_frame: 0,
            slots: vec![None; cap],
            lookup: BTreeMap::new(),
            resident_lod_counts: BTreeMap::new(),
            deferred_free: BTreeMap::new(),
            empty_tiles: BTreeMap::new(),
        }
    }

    /// Advance the atlas frame counter and release any slots whose same-frame deferred free
    /// has expired (`pinned_frame < frame`).
    pub fn begin_frame(&mut self, frame: u64) {
        if frame > self.current_frame {
            self.current_frame = frame;
            self.deferred_free.retain(|_, pinned_frame| *pinned_frame >= frame);
        }
    }

    /// O(1) check whether at least one slot (static or dynamic) is resident for
    /// `(scope_gen, layer_id, lod)`.
    pub fn has_resident_layer_lod(&self, scope_gen: u64, layer_id: u8, lod: u8) -> bool {
        self.resident_lod_counts.get(&(scope_gen, layer_id, lod)).copied().unwrap_or(0) > 0
    }

    fn inc_resident_lod(&mut self, scope_gen: u64, layer_id: u8, lod: u8) {
        let count = self.resident_lod_counts.entry((scope_gen, layer_id, lod)).or_insert(0);
        *count = count.saturating_add(1);
    }

    fn dec_resident_lod(&mut self, scope_gen: u64, layer_id: u8, lod: u8) {
        let lod_key = (scope_gen, layer_id, lod);
        if let Some(count) = self.resident_lod_counts.get_mut(&lod_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.resident_lod_counts.remove(&lod_key);
            }
        }
    }

    #[cfg(test)]
    pub const fn overview_pin_cap(&self) -> usize {
        self.pinned_overview_cap
    }

    pub const fn active_populated_layers(&self) -> usize {
        self.active_populated_layers
    }

    pub fn set_active_populated_layers(&mut self, populated_layers: usize) {
        self.active_populated_layers = populated_layers.clamp(1, 8);
    }

    /// Compute the effective per-layer visible spatial tile cap so
    /// `visible_tiles * populated_layers` fits comfortably inside usable GPU atlas static slots
    /// and CPU tile cache headroom (preventing `AllocOutcome::Full` evict-rebake livelocks on
    /// multi-layer canvases while keeping 1..6-layer desktop canvases at full `max_visible_tiles`).
    pub fn effective_max_visible_tiles(&self, base_max_visible_tiles: usize, cpu_cache_bytes: usize, populated_layers: usize) -> usize {
        let layers = populated_layers.clamp(1, 8);
        let gpu_max_slots = (self.config.max_pages as usize).saturating_mul(self.config.layout.tiles_per_page as usize);
        let gpu_reserved = self.pinned_overview_cap.max(self.config.reserved_fallback_slots).saturating_add(self.config.reserved_dynamic_slots);
        let gpu_usable_static = gpu_max_slots.saturating_sub(gpu_reserved);
        let tile_bytes = (TILE_PHYSICAL as usize).saturating_mul(TILE_PHYSICAL as usize).saturating_mul(4).max(1);
        let cpu_max_slots = cpu_cache_bytes / tile_bytes;
        let cpu_usable_static = cpu_max_slots.saturating_sub(self.pinned_overview_cap);
        let working_set_cap = gpu_usable_static.min(cpu_usable_static);
        base_max_visible_tiles.min((working_set_cap / layers).max(4))
    }

    #[cfg(test)]
    pub const fn config(&self) -> AtlasConfig {
        self.config
    }

    pub const fn layout(&self) -> PageLayout {
        self.config.layout
    }

    pub const fn scope_gen(&self) -> u64 {
        self.scope_gen
    }

    pub const fn current_pages(&self) -> u32 {
        self.current_pages
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    pub fn resident_count(&self) -> usize {
        self.lookup.len()
    }

    #[cfg(test)]
    pub fn empty_count(&self) -> usize {
        self.empty_tiles.len()
    }

    pub const fn vram_bytes(&self) -> u64 {
        self.config.layout.bytes_for_pages(self.current_pages)
    }

    pub fn next_page_count(&self) -> Option<u32> {
        self.config.next_page_count(self.current_pages)
    }

    #[cfg(test)]
    pub fn can_grow(&self) -> bool {
        self.next_page_count().is_some()
    }

    /// Expand metadata capacity after the GPU `Texture2DArray` has grown to `new_pages`.
    pub fn commit_growth(&mut self, new_pages: u32) -> Result<()> {
        if new_pages <= self.current_pages || new_pages > self.config.max_pages {
            return Err(format!("Invalid atlas growth from {} to {} pages (max {})", self.current_pages, new_pages, self.config.max_pages));
        }
        let new_cap = (new_pages as usize).saturating_mul(self.config.layout.tiles_per_page as usize);
        self.slots.resize(new_cap, None);
        self.current_pages = new_pages;
        Ok(())
    }

    /// Atomically purge all resident slots and sparse empty records on canvas/scope reset (`HIC-07`).
    pub fn reset_scope(&mut self, new_scope_gen: u64) {
        self.scope_gen = new_scope_gen;
        self.active_populated_layers = 1;
        self.current_frame = 0;
        self.slots.fill(None);
        self.lookup.clear();
        self.resident_lod_counts.clear();
        self.deferred_free.clear();
        self.empty_tiles.clear();
    }

    pub fn slot_address(&self, slot: u32) -> SlotAddress {
        self.config.layout.slot_address(slot)
    }

    pub fn slot_meta(&self, slot: u32) -> Option<LayerSlotMeta> {
        self.slots.get(slot as usize).and_then(|s| *s)
    }

    pub fn peek_slot(&self, key: LayerTileSlotKey) -> Option<(u32, LayerSlotMeta)> {
        let &slot = self.lookup.get(&key)?;
        self.slot_meta(slot).map(|meta| (slot, meta))
    }

    pub fn get_slot(&mut self, key: LayerTileSlotKey, frame: u64) -> Option<(u32, LayerSlotMeta)> {
        self.begin_frame(frame);
        let &slot = self.lookup.get(&key)?;
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.last_frame = frame;
            Some((slot, *meta))
        } else {
            None
        }
    }

    #[cfg(test)]
    pub fn presence(&self, layer_id: u8, tile: TileKey, dynamic: bool) -> TilePresence {
        let key = LayerTileSlotKey { layer_id, tile, dynamic };
        if let Some(&slot) = self.lookup.get(&key)
            && self.slots.get(slot as usize).is_some_and(Option::is_some)
        {
            return TilePresence::Resident(slot);
        }
        if !dynamic && let Some(&validated_seq) = self.empty_tiles.get(&(layer_id, tile)) {
            return TilePresence::Empty { validated_seq };
        }
        TilePresence::Missing
    }

    pub fn empty_seq(&self, layer_id: u8, tile: TileKey) -> Option<u64> {
        self.empty_tiles.get(&(layer_id, tile)).copied()
    }

    /// Returns `true` when `empty_tiles` records `(layer_id, tile)` as verified empty at a
    /// strictly newer `validated_seq` than `slot_seq` (so any older Dynamic slot is stale).
    pub fn is_superseded_by_empty(&self, layer_id: u8, tile: TileKey, scope_gen: u64, slot_seq: u64) -> bool {
        self.scope_gen == scope_gen && self.empty_tiles.get(&(layer_id, tile)).is_some_and(|&eseq| slot_seq < eseq)
    }

    #[cfg(test)]
    pub fn is_empty_at(&self, layer_id: u8, tile: TileKey, required_seq: u64) -> bool {
        self.empty_tiles.get(&(layer_id, tile)).is_some_and(|&seq| seq >= required_seq)
    }

    /// Record `(layer_id, tile)` as known empty at `validated_seq` (0 GPU slots allocated),
    /// freeing any stale static or dynamic GPU slots previously occupied by that tile.
    pub fn mark_empty(&mut self, layer_id: u8, tile: TileKey, validated_seq: u64) {
        self.remove_slot(LayerTileSlotKey { layer_id, tile, dynamic: false });
        self.remove_slot(LayerTileSlotKey { layer_id, tile, dynamic: true });
        if self.empty_tiles.len() >= MAX_EMPTY_TILE_ENTRIES
            && !self.empty_tiles.contains_key(&(layer_id, tile))
            && let Some(evict_key) = self.empty_tiles.iter().min_by_key(|(_, seq)| **seq).map(|(k, _)| *k)
        {
            self.empty_tiles.remove(&evict_key);
        }
        self.empty_tiles.insert((layer_id, tile), validated_seq);
    }

    #[cfg(test)]
    pub fn clear_empty(&mut self, layer_id: u8, tile: TileKey) {
        self.empty_tiles.remove(&(layer_id, tile));
    }

    pub fn remove_slot(&mut self, key: LayerTileSlotKey) -> Option<u32> {
        let slot = self.lookup.remove(&key)?;
        if let Some(entry) = self.slots.get_mut(slot as usize)
            && let Some(meta) = entry.take()
        {
            self.dec_resident_lod(meta.scope_gen, meta.key.layer_id, meta.key.tile.lod);
            if meta.last_frame >= self.current_frame && meta.last_frame > 0 {
                self.deferred_free.insert(slot, meta.last_frame);
            }
        }
        Some(slot)
    }

    #[cfg(test)]
    pub fn update_slot_origin(&mut self, slot: u32, origin: SlotOrigin, validated_seq: u64, kind: LayerSlotKind) {
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.origin = origin;
            meta.validated_seq = validated_seq;
            meta.kind = kind;
        }
    }

    pub fn update_validated_seq(&mut self, slot: u32, seq: u64) {
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.validated_seq = seq;
        }
    }

    pub fn set_pending_assets(&mut self, slot: u32, pending_assets: usize, assets_gen: u64) {
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.pending_assets = pending_assets;
            meta.assets_gen = assets_gen;
        }
    }

    pub fn set_dynamic_sig(&mut self, slot: u32, sig: u64) {
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.dynamic_sig = sig;
        }
    }

    pub fn set_provisional(&mut self, slot: u32, provisional: bool) {
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.provisional = provisional;
        }
    }

    pub fn set_erase_provisional(&mut self, slot: u32, erase_provisional: bool) {
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.erase_provisional = erase_provisional;
        }
    }

    #[cfg(test)]
    pub fn clear_provisional_dynamic_slots(&mut self) {
        let mut removed: Vec<(u32, LayerSlotMeta)> = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if let Some(meta) = *slot
                && meta.key.dynamic
                && meta.provisional
            {
                self.lookup.remove(&meta.key);
                *slot = None;
                removed.push((idx as u32, meta));
            }
        }
        for (slot, meta) in removed {
            self.dec_resident_lod(meta.scope_gen, meta.key.layer_id, meta.key.tile.lod);
            if meta.last_frame >= self.current_frame && meta.last_frame > 0 {
                self.deferred_free.insert(slot, meta.last_frame);
            }
        }
    }

    /// Evict ALL `dynamic: true` slots (both provisional and non-provisional) on undo/hide or
    /// non-monotonic revision barriers so cleared tiles never resurrect prior artwork.
    #[cfg(test)]
    pub fn clear_all_dynamic_slots(&mut self) {
        self.clear_dynamic_slots_for_layers(u8::MAX);
    }

    pub fn clear_dynamic_slots_for_layers(&mut self, layer_mask: u8) {
        if layer_mask == 0 {
            return;
        }
        let mut removed: Vec<(u32, LayerSlotMeta)> = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if let Some(meta) = *slot
                && meta.key.dynamic
                && 1u8.checked_shl(u32::from(meta.key.layer_id)).is_some_and(|bit| (layer_mask & bit) != 0)
            {
                self.lookup.remove(&meta.key);
                *slot = None;
                removed.push((idx as u32, meta));
            }
        }
        for (slot, meta) in removed {
            self.dec_resident_lod(meta.scope_gen, meta.key.layer_id, meta.key.tile.lod);
            if meta.last_frame >= self.current_frame && meta.last_frame > 0 {
                self.deferred_free.insert(slot, meta.last_frame);
            }
        }
    }

    /// Purge all cached static, dynamic, and empty-tile entries belonging to `layer_id` once
    /// that layer has zero retained objects, previews, or pending handoffs.
    pub fn purge_layer_slots(&mut self, layer_id: u8) {
        let mut removed: Vec<(u32, LayerSlotMeta)> = Vec::new();
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if let Some(meta) = *slot
                && meta.key.layer_id == layer_id
            {
                self.lookup.remove(&meta.key);
                *slot = None;
                removed.push((idx as u32, meta));
            }
        }
        for (slot, meta) in removed {
            self.dec_resident_lod(meta.scope_gen, meta.key.layer_id, meta.key.tile.lod);
            if meta.last_frame >= self.current_frame && meta.last_frame > 0 {
                self.deferred_free.insert(slot, meta.last_frame);
            }
        }
        self.empty_tiles.retain(|&(lid, _), _| lid != layer_id);
    }

    pub fn pinned_overview_count(&self) -> usize {
        self.slots.iter().flatten().filter(|m| m.pinned_overview).count()
    }

    pub fn set_overview_pin_cap(&mut self, cap: usize) {
        if self.pinned_overview_cap == cap {
            return;
        }
        self.pinned_overview_cap = cap;
        let mut pinned: Vec<(u64, usize)> =
            self.slots.iter().enumerate().filter_map(|(idx, s)| s.as_ref().filter(|m| m.pinned_overview).map(|m| (m.last_frame, idx))).collect();
        if pinned.len() > cap {
            pinned.sort_unstable();
            let to_unpin = pinned.len().saturating_sub(cap);
            for &(_, idx) in pinned.iter().take(to_unpin) {
                if let Some(Some(meta)) = self.slots.get_mut(idx) {
                    meta.pinned_overview = false;
                }
            }
        }
    }

    pub fn mark_overview_pinned(&mut self, layer_id: u8, tile: TileKey, scope_gen: u64, pinned: bool) -> bool {
        let key = LayerTileSlotKey { layer_id, tile, dynamic: false };
        let Some(&slot) = self.lookup.get(&key) else {
            return false;
        };
        let Some(Some(existing)) = self.slots.get(slot as usize) else {
            return false;
        };
        if existing.scope_gen != scope_gen {
            return false;
        }
        if !pinned {
            if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
                meta.pinned_overview = false;
            }
            return true;
        }
        if existing.pinned_overview {
            return true;
        }
        if self.pinned_overview_count() >= self.pinned_overview_cap {
            return false;
        }
        if let Some(Some(meta)) = self.slots.get_mut(slot as usize) {
            meta.pinned_overview = true;
            return true;
        }
        false
    }

    #[cfg(test)]
    pub fn iter_slots(&self) -> impl Iterator<Item = (u32, LayerSlotMeta)> + '_ {
        self.slots.iter().enumerate().filter_map(|(idx, s)| s.map(|meta| (idx as u32, meta)))
    }

    /// Allocate or reuse a slot for `req.key`.
    ///
    /// When `allow_grow` is `true` and all currently allocated pages are full while a higher
    /// lazy growth step exists (`4->8->12->16` desktop / `2->4` conservative), returns
    /// [`AllocOutcome::NeedsGrow`] so the caller can grow the GPU `Texture2DArray` before
    /// evicting active working-set tiles. At `max_pages` (or when `allow_grow` is `false`),
    /// applies 7-tier LRU eviction without ever evicting slots touched during `req.frame`.
    pub fn allocate(&mut self, req: SlotAllocRequest, allow_grow: bool) -> AllocOutcome {
        self.begin_frame(req.frame);
        let mut meta = LayerSlotMeta {
            key: req.key,
            scope_gen: req.scope_gen,
            validated_seq: req.validated_seq,
            origin: req.origin,
            pending_assets: 0,
            assets_gen: 0,
            last_frame: req.frame,
            kind: req.kind,
            dynamic_sig: 0,
            provisional: false,
            erase_provisional: false,
            pinned_overview: false,
        };
        if !req.key.dynamic {
            self.empty_tiles.remove(&(req.key.layer_id, req.key.tile));
        }
        if let Some(&existing) = self.lookup.get(&req.key) {
            let old_scope = self.slots.get(existing as usize).and_then(|s| *s).map(|old| (old.scope_gen, old.pinned_overview));
            if let Some((old_sg, old_pin)) = old_scope {
                meta.pinned_overview = !req.key.dynamic && old_sg == req.scope_gen && old_pin;
                if old_sg != req.scope_gen {
                    self.dec_resident_lod(old_sg, req.key.layer_id, req.key.tile.lod);
                    self.inc_resident_lod(req.scope_gen, req.key.layer_id, req.key.tile.lod);
                }
            }
            if let Some(slot) = self.slots.get_mut(existing as usize) {
                *slot = Some(meta);
            }
            return AllocOutcome::Ready(existing);
        }
        if let Some(idx) = self.slots.iter().enumerate().position(|(i, s)| s.is_none() && !self.deferred_free.contains_key(&(i as u32))) {
            let slot = idx as u32;
            if let Some(entry) = self.slots.get_mut(idx) {
                *entry = Some(meta);
            }
            self.lookup.insert(req.key, slot);
            self.inc_resident_lod(req.scope_gen, req.key.layer_id, req.key.tile.lod);
            return AllocOutcome::Ready(slot);
        }
        if allow_grow && let Some(target_pages) = self.next_page_count() {
            return AllocOutcome::NeedsGrow { target_pages };
        }

        let mut fallback_count = 0usize;
        let mut dynamic_count = 0usize;
        for s in self.slots.iter().flatten() {
            match s.kind {
                LayerSlotKind::CoarseFallback => fallback_count += 1,
                LayerSlotKind::Dynamic => dynamic_count += 1,
                LayerSlotKind::Static => {}
            }
        }
        let Some(victim) = self.find_eviction_victim(req.frame, req.kind, req.hidden_layers_mask, fallback_count, dynamic_count) else {
            return AllocOutcome::Full;
        };
        if let Some(Some(old)) = self.slots.get(victim).copied() {
            self.lookup.remove(&old.key);
            self.dec_resident_lod(old.scope_gen, old.key.layer_id, old.key.tile.lod);
        }
        let slot = victim as u32;
        if let Some(entry) = self.slots.get_mut(victim) {
            *entry = Some(meta);
        }
        self.lookup.insert(req.key, slot);
        self.inc_resident_lod(req.scope_gen, req.key.layer_id, req.key.tile.lod);
        AllocOutcome::Ready(slot)
    }

    /// 7-tier LRU eviction:
    /// - Tier `0`: hidden-layer non-pinned slots
    /// - Tier `1`: visible-layer `Static` (`CpuStatic` / `GpuStatic` / `CompleteMip` / `PostCommitHandoff`)
    /// - Tier `2`: `Dynamic` when incoming is `Dynamic` or above reserved quota
    /// - Tier `3`: `CoarseFallback` (`PartialMip` / coarse fallback) when incoming is `CoarseFallback` or above quota
    /// - Tier `4`: reserved `Dynamic`
    /// - Tier `5`: reserved `CoarseFallback`
    /// - Tier `6`: `pinned_overview` (last resort)
    ///
    /// Never evicts any slot with `meta.last_frame == frame`.
    fn find_eviction_victim(&self, frame: u64, incoming: LayerSlotKind, hidden_layers_mask: u8, fallback_count: usize, dynamic_count: usize) -> Option<usize> {
        let mut best: Option<(u8, u64, usize)> = None;
        for (idx, slot) in self.slots.iter().enumerate() {
            let Some(meta) = slot else { continue };
            if meta.last_frame == frame {
                continue;
            }
            let layer_bit = 1u8.checked_shl(u32::from(meta.key.layer_id)).unwrap_or(0);
            let is_hidden = (hidden_layers_mask & layer_bit) != 0;
            let tier = if meta.pinned_overview {
                6u8
            } else if is_hidden {
                0u8
            } else {
                match meta.kind {
                    LayerSlotKind::Static => 1u8,
                    LayerSlotKind::Dynamic => {
                        if incoming == LayerSlotKind::Dynamic || dynamic_count > self.config.reserved_dynamic_slots {
                            2u8
                        } else {
                            4u8
                        }
                    }
                    LayerSlotKind::CoarseFallback => {
                        if incoming == LayerSlotKind::CoarseFallback || fallback_count > self.config.reserved_fallback_slots {
                            3u8
                        } else {
                            5u8
                        }
                    }
                }
            };
            let cand = (tier, meta.last_frame, idx);
            if best.is_none_or(|b| cand < b) {
                best = Some(cand);
            }
        }
        best.map(|(_, _, idx)| idx)
    }
}

/// Allocate a `Texture2DArray` of `pages` slices sized `layout.page_side × layout.page_side`.
pub(crate) fn create_tile_atlas_texture(device: &wgpu::Device, layout: PageLayout, pages: u32, label: &str) -> (wgpu::Texture, wgpu::TextureView) {
    let slices = pages.max(1);
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d { width: layout.page_side, height: layout.page_side, depth_or_array_layers: slices },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let array_view = texture.create_view(&wgpu::TextureViewDescriptor {
        label: Some("world layer atlas array view"),
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    (texture, array_view)
}

/// Clear every slice in `slice_range` to `Color::TRANSPARENT` once via a render pass.
///
/// Mitigates uninitialized VRAM garbage on Intel Iris Xe DX12 (`CREATE_NOT_ZEROED`, `#3552`).
pub(crate) fn clear_atlas_slices_transparent(encoder: &mut wgpu::CommandEncoder, texture: &wgpu::Texture, slice_range: Range<u32>) {
    for slice in slice_range {
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("world layer atlas clear slice"),
            dimension: Some(wgpu::TextureViewDimension::D2),
            base_array_layer: slice,
            array_layer_count: Some(1),
            ..Default::default()
        });
        let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("world layer atlas clear transparent"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
    }
}

/// Allocate a new paged atlas `Texture2DArray` and clear all `0..pages` slices to transparent.
pub(crate) fn initialize_tile_atlas_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: PageLayout,
    pages: u32,
    label: &str,
) -> (wgpu::Texture, wgpu::TextureView) {
    let slices = pages.max(1);
    let (texture, view) = create_tile_atlas_texture(device, layout, slices, label);
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world layer atlas init clear") });
    clear_atlas_slices_transparent(&mut encoder, &texture, 0..slices);
    queue.submit([encoder.finish()]);
    (texture, view)
}

/// Lazily grow an existing paged atlas `Texture2DArray` from `old_pages` to `new_pages`,
/// copying slices `0..old_pages` via `copy_texture_to_texture` and clearing new slices
/// `old_pages..new_pages` to `Color::TRANSPARENT`.
pub(crate) fn grow_tile_atlas_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    old_texture: &wgpu::Texture,
    layout: PageLayout,
    old_pages: u32,
    new_pages: u32,
) -> Result<(wgpu::Texture, wgpu::TextureView)> {
    if new_pages <= old_pages {
        return Err(format!("Atlas GPU grow requires new_pages ({new_pages}) > old_pages ({old_pages})"));
    }
    let (new_texture, new_view) = create_tile_atlas_texture(device, layout, new_pages, "world layer atlas grown");
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("world layer atlas grow") });
    if old_pages > 0 {
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo { texture: old_texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyTextureInfo { texture: &new_texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::Extent3d { width: layout.page_side, height: layout.page_side, depth_or_array_layers: old_pages },
        );
    }
    clear_atlas_slices_transparent(&mut encoder, &new_texture, old_pages..new_pages);
    queue.submit([encoder.finish()]);
    Ok((new_texture, new_view))
}

/// Staging context for uploading a `260×260` RGBA8 tile into the paged atlas.
pub(crate) struct AtlasTileUpload<'a> {
    pub staging_ring: &'a wgpu::Buffer,
    pub staging_offset: u64,
    pub pad_scratch: &'a mut [u8],
    pub tile_rgba8: &'a [u8],
    pub atlas_texture: &'a wgpu::Texture,
    pub addr: SlotAddress,
}

/// Copy one row-aligned (`ALIGNED_ROW_BYTES = 1280 B`, `260` rows) GPU-packed RGBA8 tile
/// directly from `src_buf` at `src_offset` into `addr` of `atlas_texture` with zero CPU staging.
pub(crate) fn copy_aligned_buffer_to_atlas_slot(
    encoder: &mut wgpu::CommandEncoder,
    src_buf: &wgpu::Buffer,
    src_offset: u64,
    atlas_texture: &wgpu::Texture,
    addr: SlotAddress,
) {
    encoder.copy_buffer_to_texture(
        wgpu::TexelCopyBufferInfo {
            buffer: src_buf,
            layout: wgpu::TexelCopyBufferLayout { offset: src_offset, bytes_per_row: Some(ALIGNED_ROW_BYTES), rows_per_image: Some(TILE_PHYSICAL) },
        },
        wgpu::TexelCopyTextureInfo {
            texture: atlas_texture,
            mip_level: 0,
            origin: wgpu::Origin3d { x: addr.origin_x, y: addr.origin_y, z: addr.slice },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::Extent3d { width: TILE_PHYSICAL, height: TILE_PHYSICAL, depth_or_array_layers: 1 },
    );
}

/// Copy one tightly-packed `260×260×4` premultiplied RGBA8 tile into `upload.addr` of
/// `upload.atlas_texture` via the shared row-aligned staging ring.
pub(crate) fn write_tile_to_atlas(encoder: &mut wgpu::CommandEncoder, queue: &wgpu::Queue, upload: AtlasTileUpload<'_>) -> Result<()> {
    pad_tile_rows(upload.tile_rgba8, upload.pad_scratch)?;
    queue.write_buffer(upload.staging_ring, upload.staging_offset, upload.pad_scratch);
    copy_aligned_buffer_to_atlas_slot(encoder, upload.staging_ring, upload.staging_offset, upload.atlas_texture, upload.addr);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(layer_id: u8, lod: u8, tx: i128, ty: i128, dynamic: bool) -> LayerTileSlotKey {
        LayerTileSlotKey { layer_id, tile: TileKey { lod, tx, ty }, dynamic }
    }

    fn req(key: LayerTileSlotKey, kind: LayerSlotKind, origin: SlotOrigin, frame: u64, hidden_layers_mask: u8) -> SlotAllocRequest {
        SlotAllocRequest { key, kind, origin, validated_seq: frame, scope_gen: 1, frame, hidden_layers_mask }
    }

    #[test]
    fn page_layout_standard_and_downlevel_dimensions_and_vram() {
        let std_layout = PageLayout::for_max_texture_dimension_2d(8192);
        assert_eq!(std_layout.page_grid, 8);
        assert_eq!(std_layout.tiles_per_page, 64);
        assert_eq!(std_layout.page_side, 2080);
        // 4 pages = 69,222,400 B (~66.02 MiB), 16 pages = 276,889,600 B (~264.06 MiB)
        assert_eq!(std_layout.bytes_for_pages(4), 69_222_400);
        assert_eq!(std_layout.bytes_for_pages(12), 207_667_200);
        assert_eq!(std_layout.bytes_for_pages(16), 276_889_600);
        assert_eq!(std_layout.bytes_for_pages(2), 34_611_200);

        let exact = PageLayout::for_max_texture_dimension_2d(2080);
        assert_eq!(exact, std_layout);

        let downlevel = PageLayout::for_max_texture_dimension_2d(2048);
        assert_eq!(downlevel.page_grid, 7);
        assert_eq!(downlevel.tiles_per_page, 49);
        assert_eq!(downlevel.page_side, 1820);
        assert!(downlevel.page_side <= 2048);
    }

    #[test]
    fn lazy_page_growth_steps_desktop_and_conservative() {
        let desktop = AtlasConfig::desktop(8192, 256);
        assert_eq!(desktop.initial_pages, 4);
        assert_eq!(desktop.max_pages, 16);
        assert_eq!(desktop.next_page_count(4), Some(8));
        assert_eq!(desktop.next_page_count(8), Some(12));
        assert_eq!(desktop.next_page_count(12), Some(16));
        assert_eq!(desktop.next_page_count(16), None);

        let mut atlas = PerLayerTileAtlas::new(desktop, 1);
        assert_eq!(atlas.capacity(), 256);
        // Fill all 256 initial slots.
        for i in 0..256i128 {
            let out = atlas.allocate(req(key(0, 10, i, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 1, 0), true);
            assert_eq!(out, AllocOutcome::Ready(i as u32));
        }
        // 257th slot triggers lazy growth 4 -> 8.
        let grow1 = atlas.allocate(req(key(1, 10, 0, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 2, 0), true);
        assert_eq!(grow1, AllocOutcome::NeedsGrow { target_pages: 8 });
        atlas.commit_growth(8).unwrap();
        assert_eq!(atlas.current_pages(), 8);
        assert_eq!(atlas.capacity(), 512);
        for i in 0..256i128 {
            let out = atlas.allocate(req(key(1, 10, i, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 2, 0), true);
            assert_eq!(out, AllocOutcome::Ready((256 + i) as u32));
        }
        // 513th slot triggers lazy growth 8 -> 12.
        let grow2 = atlas.allocate(req(key(2, 10, 0, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 3, 0), true);
        assert_eq!(grow2, AllocOutcome::NeedsGrow { target_pages: 12 });
        atlas.commit_growth(12).unwrap();
        assert_eq!(atlas.current_pages(), 12);
        assert_eq!(atlas.capacity(), 768);
        assert!(atlas.can_grow());
        for i in 0..256i128 {
            let out = atlas.allocate(req(key(2, 10, i, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 3, 0), true);
            assert_eq!(out, AllocOutcome::Ready((512 + i) as u32));
        }
        // 769th slot triggers lazy growth 12 -> 16.
        let grow3 = atlas.allocate(req(key(3, 10, 0, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 4, 0), true);
        assert_eq!(grow3, AllocOutcome::NeedsGrow { target_pages: 16 });
        atlas.commit_growth(16).unwrap();
        assert_eq!(atlas.current_pages(), 16);
        assert_eq!(atlas.capacity(), 1024);
        assert!(!atlas.can_grow());

        // Conservative: 2 -> 4.
        let cons = AtlasConfig::conservative(8192, 256);
        assert_eq!(cons.initial_pages, 2);
        assert_eq!(cons.max_pages, 4);
        assert_eq!(cons.next_page_count(2), Some(4));
        assert_eq!(cons.next_page_count(4), None);

        // Clamped max_array_layers adapter.
        let tiny = AtlasConfig::desktop(2048, 3);
        assert_eq!(tiny.initial_pages, 3);
        assert_eq!(tiny.max_pages, 3);
        assert_eq!(tiny.next_page_count(3), None);
    }

    #[test]
    fn atlas_uv_mapping_stays_strictly_inside_cell_apron() {
        for layout in [PageLayout::standard(), PageLayout::downlevel()] {
            for slot in 0..(layout.tiles_per_page * 2) {
                let addr = layout.slot_address(slot);
                let uv = layout.full_logical_atlas_uv(slot);
                let cell_u0 = addr.col as f32 / layout.page_grid as f32;
                let cell_v0 = addr.row as f32 / layout.page_grid as f32;
                let cell_u1 = (addr.col + 1) as f32 / layout.page_grid as f32;
                let cell_v1 = (addr.row + 1) as f32 / layout.page_grid as f32;
                assert!(uv[0] > cell_u0 && uv[2] < cell_u1, "slot {slot} u out of apron");
                assert!(uv[1] > cell_v0 && uv[3] < cell_v1, "slot {slot} v out of apron");
                let expected_span = (TILE_LOGICAL as f32) / (layout.page_side as f32);
                assert!(((uv[2] - uv[0]) - expected_span).abs() < 1e-6);
                assert!(((uv[3] - uv[1]) - expected_span).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn sparse_empty_tracking_skips_allocation_and_frees_erased_slot() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::conservative(8192, 256), 1);
        let tile = TileKey { lod: 10, tx: 3, ty: -2 };
        atlas.mark_empty(2, tile, 10);
        assert_eq!(atlas.resident_count(), 0);
        assert_eq!(atlas.empty_count(), 1);
        assert!(atlas.is_empty_at(2, tile, 10));
        assert!(!atlas.is_empty_at(2, tile, 11));
        assert_eq!(atlas.presence(2, tile, false), TilePresence::Empty { validated_seq: 10 });

        // Allocating a static tile clears the empty entry.
        let AllocOutcome::Ready(slot) = atlas.allocate(req(key(2, 10, 3, -2, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 11, 0), false) else {
            panic!("expected slot");
        };
        assert_eq!(atlas.resident_count(), 1);
        assert_eq!(atlas.empty_count(), 0);
        assert_eq!(atlas.presence(2, tile, false), TilePresence::Resident(slot));

        // Erasing the tile back to empty frees its GPU slot immediately.
        atlas.mark_empty(2, tile, 12);
        assert_eq!(atlas.resident_count(), 0);
        assert_eq!(atlas.presence(2, tile, false), TilePresence::Empty { validated_seq: 12 });
    }

    #[test]
    fn seven_tier_lru_eviction_order_and_same_frame_protection() {
        // Use a tiny 1-page-clamped (7 slots via downlevel? No, fill all slots cleanly) atlas.
        let mut cfg = AtlasConfig::conservative(2048, 1);
        cfg.reserved_dynamic_slots = 1;
        cfg.reserved_fallback_slots = 1;
        cfg.overview_pin_cap = 1;
        let mut atlas = PerLayerTileAtlas::new(cfg, 1);
        let cap = atlas.capacity();

        // Populate 7 distinct priority representatives on frame 1..=7, and lock the remaining
        // slots to the incoming frame (100) so only these 7 candidates compete!
        // Slot 0: tier 6 (pinned overview, oldest frame=1)
        assert_eq!(atlas.allocate(req(key(0, 12, 0, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 1, 0), false), AllocOutcome::Ready(0));
        assert!(atlas.mark_overview_pinned(0, TileKey { lod: 12, tx: 0, ty: 0 }, 1, true));
        // Slot 1: tier 5 (reserved coarse fallback, frame=2)
        assert_eq!(
            atlas.allocate(
                req(key(0, 11, 1, 0, false), LayerSlotKind::CoarseFallback, SlotOrigin::PartialMip { valid_mask: 0b0011, mip_depth: 1 }, 2, 0),
                false
            ),
            AllocOutcome::Ready(1)
        );
        // Slot 2: tier 4 (reserved dynamic, frame=3)
        assert_eq!(atlas.allocate(req(key(0, 10, 2, 0, true), LayerSlotKind::Dynamic, SlotOrigin::Dynamic, 3, 0), false), AllocOutcome::Ready(2));
        // Slot 3: tier 3 (excess coarse fallback -> 2 fallback slots > reserved 1, frame=4)
        assert_eq!(
            atlas.allocate(
                req(key(0, 11, 3, 0, false), LayerSlotKind::CoarseFallback, SlotOrigin::PartialMip { valid_mask: 0b0101, mip_depth: 1 }, 4, 0),
                false
            ),
            AllocOutcome::Ready(3)
        );
        // Slot 4: tier 2 (excess dynamic -> 2 dynamic slots > reserved 1, frame=5)
        assert_eq!(atlas.allocate(req(key(0, 10, 4, 0, true), LayerSlotKind::Dynamic, SlotOrigin::Dynamic, 5, 0), false), AllocOutcome::Ready(4));
        // Slot 5: tier 1 (visible static, frame=6)
        assert_eq!(
            atlas.allocate(req(key(0, 10, 5, 0, false), LayerSlotKind::Static, SlotOrigin::CompleteMip { mip_depth: 1 }, 6, 0), false),
            AllocOutcome::Ready(5)
        );
        // Slot 6: tier 0 (hidden layer 3 static, newest old frame=7)
        assert_eq!(atlas.allocate(req(key(3, 10, 6, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 7, 0), false), AllocOutcome::Ready(6));

        // Fill slots 7..cap on frame 100 so they are protected by same-frame lock.
        for i in 7..cap {
            assert_eq!(
                atlas.allocate(req(key(1, 10, i as i128, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, 0), false),
                AllocOutcome::Ready(i as u32)
            );
        }

        // Layer 3 is hidden (mask = 1 << 3). Evict one by one on frame 100 with incoming Static!
        let hidden_mask = 1u8 << 3;
        // 1st victim: Tier 0 (hidden layer slot 6)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 100, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(6)
        );
        // 2nd victim: Tier 1 (visible static slot 5)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 101, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(5)
        );
        // 3rd victim: Tier 2 (excess dynamic: slots 2 & 4 compete -> oldest frame=3 is slot 2!)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 102, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(2)
        );
        // Now dynamic_count == 1 == reserved_dynamic_slots, so slot 4 drops to Tier 4!
        // 4th victim: Tier 3 (excess fallback: slots 1 & 3 compete -> oldest frame=2 is slot 1!)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 103, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(1)
        );
        // Now fallback_count == 1 == reserved_fallback_slots, so slot 3 drops to Tier 5!
        // 5th victim: Tier 4 (reserved dynamic slot 4)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 104, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(4)
        );
        // 6th victim: Tier 5 (reserved fallback slot 3)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 105, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(3)
        );
        // 7th victim: Tier 6 (pinned overview slot 0, absolute last resort)
        assert_eq!(
            atlas.allocate(req(key(2, 10, 106, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false),
            AllocOutcome::Ready(0)
        );
        // 8th allocation on the same frame 100: every slot was touched on frame 100 -> Full!
        assert_eq!(atlas.allocate(req(key(2, 10, 107, 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 100, hidden_mask), false), AllocOutcome::Full);
    }

    #[test]
    fn scope_reset_clears_all_slots_and_empty_cache_with_zero_leaks() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::conservative(8192, 256), 1);
        for layer in 0..4u8 {
            let out = atlas.allocate(req(key(layer, 10, i128::from(layer), 0, false), LayerSlotKind::Static, SlotOrigin::CpuStatic, 1, 0), false);
            assert!(matches!(out, AllocOutcome::Ready(_)));
            atlas.mark_empty(layer, TileKey { lod: 10, tx: 99, ty: i128::from(layer) }, 1);
        }
        assert_eq!(atlas.resident_count(), 4);
        assert_eq!(atlas.empty_count(), 4);

        atlas.reset_scope(2);
        assert_eq!(atlas.scope_gen(), 2);
        assert_eq!(atlas.resident_count(), 0);
        assert_eq!(atlas.empty_count(), 0);
        assert_eq!(atlas.iter_slots().count(), 0);
        // First allocation after reset reuses slot 0 cleanly.
        assert_eq!(
            atlas.allocate(
                SlotAllocRequest {
                    key: key(0, 10, 0, 0, false),
                    kind: LayerSlotKind::Static,
                    origin: SlotOrigin::CpuStatic,
                    validated_seq: 1,
                    scope_gen: 2,
                    frame: 1,
                    hidden_layers_mask: 0,
                },
                false
            ),
            AllocOutcome::Ready(0)
        );
    }

    #[test]
    fn ew05_same_frame_mark_empty_defers_slot_reclaim_until_next_frame() {
        let mut atlas = PerLayerTileAtlas::new(AtlasConfig::conservative(8192, 256), 1);
        let tile_a = TileKey { lod: 94, tx: 1, ty: 2 };
        let key_a = key(0, 94, 1, 2, false);
        let key_b = key(1, 94, 3, 4, false);
        let key_c = key(2, 94, 5, 6, false);

        // Allocate key_a on frame 1 -> gets slot 0.
        let AllocOutcome::Ready(slot_s) = atlas.allocate(req(key_a, LayerSlotKind::Static, SlotOrigin::CpuStatic, 1, 0), false) else {
            panic!("expected initial allocation");
        };
        assert_eq!(slot_s, 0);
        assert!(atlas.has_resident_layer_lod(1, 0, 94));

        // Touch slot S on frame 10 via get_slot, then mark_empty on the SAME frame 10.
        assert!(atlas.get_slot(key_a, 10).is_some());
        atlas.mark_empty(0, tile_a, 10);
        assert_eq!(atlas.resident_count(), 0);
        assert!(!atlas.has_resident_layer_lod(1, 0, 94));
        assert_eq!(atlas.presence(0, tile_a, false), TilePresence::Empty { validated_seq: 10 });

        // Allocating a foreign key on the SAME frame 10 MUST NOT reclaim slot S!
        let AllocOutcome::Ready(slot_b) = atlas.allocate(req(key_b, LayerSlotKind::Static, SlotOrigin::CpuStatic, 10, 0), false) else {
            panic!("expected frame-10 foreign allocation");
        };
        assert_ne!(slot_b, slot_s, "same-frame mark_empty must defer freeing slot S so frame-10 allocate cannot overwrite it");

        // Advancing to frame 11 makes slot S cleanly reclaimable!
        atlas.begin_frame(11);
        let AllocOutcome::Ready(slot_c) = atlas.allocate(req(key_c, LayerSlotKind::Static, SlotOrigin::CpuStatic, 11, 0), false) else {
            panic!("expected frame-11 allocation");
        };
        assert_eq!(slot_c, slot_s, "slot S must become reclaimable once frame advances to 11");
    }
}
