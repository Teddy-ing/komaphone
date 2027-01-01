//! Content-addressed LRU GPU storage pool for brush tip mip pyramids and texture patterns
//! (`TRL-09-B` + `PERF-09B`).
//!
//! Stores all active tip `Mips` chains and level-adjusted `PatternImage` textures inside one
//! bounded `storage array<f32>` buffer paired with a `GpuMipMeta` descriptor table (`offset`,
//! `width`, `height`, `_pad`), enabling exact manual `f32` bilinear sampling in WGSL compute
//! kernels with zero hardware 8-bit filter drift and zero per-stroke bind-group churn.

// Wired into `WorldGpu` by `run3-integ` (`brush_baker.rs` / `brush_live.rs`).
#![allow(dead_code)]

use std::collections::HashMap;

use eframe::wgpu;
use photocraft_paint::tile::{Mips, PatternImage};

/// Desktop GPU asset pool capacity (`16 MiB` = `4_194_304` `f32` samples).
pub(crate) const ASSET_POOL_BYTES_DESKTOP: u64 = 16 * 1024 * 1024;
/// Conservative / Safe-GPU asset pool capacity (`6 MiB` = `1_572_864` `f32` samples).
pub(crate) const ASSET_POOL_BYTES_CONSERVATIVE: u64 = 6 * 1024 * 1024;

/// Maximum `GpuMipMeta` descriptor entries in desktop mode (`1024 * 16 B = 16 KiB`).
pub(crate) const MAX_MIP_META_ENTRIES_DESKTOP: u32 = 1024;
/// Maximum `GpuMipMeta` descriptor entries in conservative mode (`384 * 16 B = 6 KiB`).
pub(crate) const MAX_MIP_META_ENTRIES_CONSERVATIVE: u32 = 384;

/// Byte size of one WGSL `GpuMipMeta` record (`4 x u32`).
pub(crate) const MIP_META_STRIDE_BYTES: usize = 16;

/// WGSL `GpuMipMeta` descriptor (`16` bytes, 16-byte aligned).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GpuMipMeta {
    /// Start index into `asset_f32: array<f32>`.
    pub offset: u32,
    pub width: u32,
    pub height: u32,
    pub _pad: u32,
}

impl GpuMipMeta {
    #[inline]
    pub(crate) fn to_le_bytes(self) -> [u8; MIP_META_STRIDE_BYTES] {
        let mut out = [0u8; MIP_META_STRIDE_BYTES];
        out[0..4].copy_from_slice(&self.offset.to_le_bytes());
        out[4..8].copy_from_slice(&self.width.to_le_bytes());
        out[8..12].copy_from_slice(&self.height.to_le_bytes());
        out[12..16].copy_from_slice(&self._pad.to_le_bytes());
        out
    }
}

/// Host metadata for one resident tip mip pyramid or pattern texture.
#[derive(Clone, Debug)]
struct AssetEntry {
    float_offset: u32,
    float_len: u32,
    meta_base: u32,
    level_count: u32,
    /// Relative `(offset_within_entry, width, height)` per mip level (`len == level_count`).
    levels: Vec<(u32, u32, u32)>,
    /// Compact host mirror of this entry's float samples for zero-readback compaction.
    samples: Vec<f32>,
    /// Batch generation when this entry was last referenced (pins it for the active batch).
    last_batch: u64,
    /// Monotonic LRU access counter for oldest-first eviction.
    last_tick: u64,
}

/// Coalesced free-range list over `[0, cap)`.
#[derive(Clone, Debug, Default)]
struct FreeRanges {
    /// Sorted, non-overlapping, non-adjacent `(start, len)` free intervals.
    ranges: Vec<(u32, u32)>,
}

impl FreeRanges {
    fn reset_full(&mut self, cap: u32) {
        self.ranges.clear();
        if cap > 0 {
            self.ranges.push((0, cap));
        }
    }

    fn alloc(&mut self, needed: u32) -> Option<u32> {
        if needed == 0 {
            return Some(0);
        }
        // Best-fit keeps small gaps reusable and minimizes fragmentation.
        let mut best_idx: Option<usize> = None;
        let mut best_len = u32::MAX;
        for (i, &(_, len)) in self.ranges.iter().enumerate() {
            if len >= needed && len < best_len {
                best_idx = Some(i);
                best_len = len;
                if len == needed {
                    break;
                }
            }
        }
        let idx = best_idx?;
        let &(start, len) = self.ranges.get(idx)?;
        if len == needed {
            self.ranges.remove(idx);
        } else if let Some(slot) = self.ranges.get_mut(idx) {
            *slot = (start.saturating_add(needed), len.saturating_sub(needed));
        }
        Some(start)
    }

    fn free(&mut self, start: u32, len: u32) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len);
        let pos = self.ranges.partition_point(|&(s, _)| s < start);
        self.ranges.insert(pos, (start, len));

        // Coalesce with next interval if adjacent.
        if pos + 1 < self.ranges.len()
            && let Some(&(ns, nlen)) = self.ranges.get(pos + 1)
            && end == ns
        {
            if let Some(cur) = self.ranges.get_mut(pos) {
                cur.1 = cur.1.saturating_add(nlen);
            }
            self.ranges.remove(pos + 1);
        }
        // Coalesce with previous interval if adjacent.
        if pos > 0
            && let Some(&(ps, plen)) = self.ranges.get(pos - 1)
            && ps.saturating_add(plen) == start
            && let Some(&(_, clen)) = self.ranges.get(pos)
        {
            if let Some(prev) = self.ranges.get_mut(pos - 1) {
                prev.1 = prev.1.saturating_add(clen);
            }
            self.ranges.remove(pos);
        }
    }
}

/// Content-addressed `[u8; 32]` LRU GPU storage pool for tip mip chains and texture patterns.
pub(crate) struct GpuBrushAssetPool {
    asset_f32_buf: wgpu::Buffer,
    mip_meta_buf: wgpu::Buffer,
    cap_floats: u32,
    cap_metas: u32,
    used_floats: u32,
    used_metas: u32,
    free_floats: FreeRanges,
    free_metas: FreeRanges,
    entries: HashMap<[u8; 32], AssetEntry>,
    current_batch: u64,
    has_pinned_in_batch: bool,
    tick: u64,
    scratch_bytes: Vec<u8>,
}

impl GpuBrushAssetPool {
    /// Allocate a new GPU brush asset pool sized for desktop (`16 MiB`) or conservative (`6 MiB`).
    pub(crate) fn new(device: &wgpu::Device, conservative: bool) -> Self {
        let cap_bytes = if conservative { ASSET_POOL_BYTES_CONSERVATIVE } else { ASSET_POOL_BYTES_DESKTOP };
        let cap_metas = if conservative { MAX_MIP_META_ENTRIES_CONSERVATIVE } else { MAX_MIP_META_ENTRIES_DESKTOP };
        Self::new_with_capacity(device, cap_bytes, cap_metas)
    }

    /// Allocate a pool with explicit byte and descriptor caps (clamped to `>= 64 B` / `>= 4` metas).
    pub(crate) fn new_with_capacity(device: &wgpu::Device, cap_bytes: u64, cap_metas: u32) -> Self {
        let clamped_bytes = cap_bytes.max(64).next_multiple_of(4);
        let cap_floats = u32::try_from(clamped_bytes / 4).unwrap_or(u32::MAX / 4).max(16);
        let actual_float_bytes = u64::from(cap_floats).saturating_mul(4);
        let cap_metas = cap_metas.max(4);
        let actual_meta_bytes = u64::from(cap_metas).saturating_mul(MIP_META_STRIDE_BYTES as u64);

        let asset_f32_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush asset f32 pool"),
            size: actual_float_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mip_meta_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush asset mip meta"),
            size: actual_meta_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let mut free_floats = FreeRanges::default();
        free_floats.reset_full(cap_floats);
        let mut free_metas = FreeRanges::default();
        free_metas.reset_full(cap_metas);

        Self {
            asset_f32_buf,
            mip_meta_buf,
            cap_floats,
            cap_metas,
            used_floats: 0,
            used_metas: 0,
            free_floats,
            free_metas,
            entries: HashMap::new(),
            current_batch: 1,
            has_pinned_in_batch: false,
            tick: 0,
            scratch_bytes: Vec::new(),
        }
    }

    /// Advance the batch pin generation before encoding a new GPU command buffer.
    ///
    /// Assets touched after `begin_batch()` are pinned for the remainder of this batch so they
    /// are never evicted or relocated while an unsubmitted command buffer still references them.
    pub(crate) fn begin_batch(&mut self) {
        self.current_batch = self.current_batch.saturating_add(1);
        self.has_pinned_in_batch = false;
    }

    /// Ensure all mip levels of `mips` (`0..mips.levels.len()`) are resident under `key`.
    /// Returns the base `GpuMipMeta` index (`level L` resides at `base + L`), or `None` if
    /// invalid, empty, or unable to fit without displacing current-batch pinned assets.
    pub(crate) fn ensure_tip_mips(&mut self, _device: &wgpu::Device, queue: &wgpu::Queue, key: [u8; 32], mips: &Mips) -> Option<u32> {
        if let Some(base) = self.touch_existing(key) {
            return Some(base);
        }
        if mips.levels.is_empty() {
            return None;
        }
        let level_count = u32::try_from(mips.levels.len()).ok()?;
        let mut total_floats = 0u32;
        let mut rel_levels = Vec::with_capacity(mips.levels.len());
        for &(w, h, ref data) in &mips.levels {
            let w_u32 = u32::try_from(w).ok()?;
            let h_u32 = u32::try_from(h).ok()?;
            let expected = w.checked_mul(h)?;
            if w_u32 == 0 || h_u32 == 0 || data.len() != expected {
                return None;
            }
            let len_u32 = u32::try_from(expected).ok()?;
            rel_levels.push((total_floats, w_u32, h_u32));
            total_floats = total_floats.checked_add(len_u32)?;
        }
        let mut samples = Vec::with_capacity(total_floats as usize);
        for (_, _, data) in &mips.levels {
            samples.extend_from_slice(data);
        }
        self.insert_entry(queue, key, total_floats, level_count, rel_levels, samples)
    }

    /// Ensure `pat` (`PatternImage`) is resident under `key`.
    /// Returns its `GpuMipMeta` index, or `None` if invalid or unable to fit without displacing
    /// current-batch pinned assets.
    pub(crate) fn ensure_pattern(&mut self, _device: &wgpu::Device, queue: &wgpu::Queue, key: [u8; 32], pat: &PatternImage) -> Option<u32> {
        if let Some(base) = self.touch_existing(key) {
            return Some(base);
        }
        let w_u32 = u32::try_from(pat.width).ok()?;
        let h_u32 = u32::try_from(pat.height).ok()?;
        let expected = pat.width.checked_mul(pat.height)?;
        if w_u32 == 0 || h_u32 == 0 || pat.data.len() != expected {
            return None;
        }
        let total_floats = u32::try_from(expected).ok()?;
        let rel_levels = vec![(0, w_u32, h_u32)];
        let samples = pat.data.clone();
        self.insert_entry(queue, key, total_floats, 1, rel_levels, samples)
    }

    /// Look up the `GpuMipMeta` index for `(key, level)` without mutating LRU state.
    pub(crate) fn mip_meta_index(&self, key: [u8; 32], level: u32) -> Option<u32> {
        let entry = self.entries.get(&key)?;
        if level >= entry.level_count {
            return None;
        }
        entry.meta_base.checked_add(level)
    }

    /// Number of resident mip levels for `key` (`1` for patterns, `>= 1` for tip pyramids).
    pub(crate) fn level_count(&self, key: [u8; 32]) -> Option<u32> {
        self.entries.get(&key).map(|e| e.level_count)
    }

    /// Return `(asset_f32_buf, mip_meta_buf)` for shader bind groups.
    pub(crate) fn buffers(&self) -> (&wgpu::Buffer, &wgpu::Buffer) {
        (&self.asset_f32_buf, &self.mip_meta_buf)
    }

    /// Total allocated GPU VRAM bytes for the asset pool and descriptor table.
    pub(crate) fn vram_bytes(&self) -> u64 {
        u64::from(self.cap_floats).saturating_mul(4).saturating_add(u64::from(self.cap_metas).saturating_mul(MIP_META_STRIDE_BYTES as u64))
    }

    /// Number of currently cached entries.
    pub(crate) fn live_entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Currently occupied float samples in the pool.
    pub(crate) fn used_floats(&self) -> u32 {
        self.used_floats
    }

    /// Total float sample capacity of the pool.
    pub(crate) fn cap_floats(&self) -> u32 {
        self.cap_floats
    }

    /// Drop all resident cache metadata and reset free ranges (keeps allocated GPU buffers).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.used_floats = 0;
        self.used_metas = 0;
        self.free_floats.reset_full(self.cap_floats);
        self.free_metas.reset_full(self.cap_metas);
        self.has_pinned_in_batch = false;
        self.scratch_bytes.clear();
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.saturating_add(1);
        self.tick
    }

    fn touch_existing(&mut self, key: [u8; 32]) -> Option<u32> {
        if !self.entries.contains_key(&key) {
            return None;
        }
        let tick = self.next_tick();
        let batch = self.current_batch;
        let entry = self.entries.get_mut(&key)?;
        entry.last_batch = batch;
        entry.last_tick = tick;
        self.has_pinned_in_batch = true;
        Some(entry.meta_base)
    }

    fn insert_entry(
        &mut self,
        queue: &wgpu::Queue,
        key: [u8; 32],
        needed_floats: u32,
        needed_metas: u32,
        rel_levels: Vec<(u32, u32, u32)>,
        samples: Vec<f32>,
    ) -> Option<u32> {
        if needed_floats == 0 || needed_metas == 0 || needed_floats > self.cap_floats || needed_metas > self.cap_metas {
            return None;
        }
        let (float_offset, meta_base) = self.allocate_space(queue, needed_floats, needed_metas)?;
        self.upload_entry(queue, float_offset, meta_base, &rel_levels, &samples);

        let tick = self.next_tick();
        let batch = self.current_batch;
        self.used_floats = self.used_floats.saturating_add(needed_floats);
        self.used_metas = self.used_metas.saturating_add(needed_metas);
        self.has_pinned_in_batch = true;
        self.entries.insert(
            key,
            AssetEntry {
                float_offset,
                float_len: needed_floats,
                meta_base,
                level_count: needed_metas,
                levels: rel_levels,
                samples,
                last_batch: batch,
                last_tick: tick,
            },
        );
        Some(meta_base)
    }

    fn try_alloc_pair(&mut self, needed_floats: u32, needed_metas: u32) -> Option<(u32, u32)> {
        let f_off = self.free_floats.alloc(needed_floats)?;
        if let Some(m_off) = self.free_metas.alloc(needed_metas) {
            Some((f_off, m_off))
        } else {
            self.free_floats.free(f_off, needed_floats);
            None
        }
    }

    fn allocate_space(&mut self, queue: &wgpu::Queue, needed_floats: u32, needed_metas: u32) -> Option<(u32, u32)> {
        if let Some(pair) = self.try_alloc_pair(needed_floats, needed_metas) {
            return Some(pair);
        }

        // Evict oldest unpinned entries one by one until a contiguous range opens up.
        while let Some(victim_key) = self.oldest_evictable_key() {
            if let Some(evicted) = self.entries.remove(&victim_key) {
                self.used_floats = self.used_floats.saturating_sub(evicted.float_len);
                self.used_metas = self.used_metas.saturating_sub(evicted.level_count);
                self.free_floats.free(evicted.float_offset, evicted.float_len);
                self.free_metas.free(evicted.meta_base, evicted.level_count);
            }
            if let Some(pair) = self.try_alloc_pair(needed_floats, needed_metas) {
                return Some(pair);
            }
        }

        // If nothing is pinned in the current batch yet, compact remaining live entries from 0
        // to eliminate external fragmentation safely before encoding any dispatches.
        if !self.has_pinned_in_batch
            && self.cap_floats.saturating_sub(self.used_floats) >= needed_floats
            && self.cap_metas.saturating_sub(self.used_metas) >= needed_metas
        {
            self.compact_live_entries(queue);
            return self.try_alloc_pair(needed_floats, needed_metas);
        }
        None
    }

    fn oldest_evictable_key(&self) -> Option<[u8; 32]> {
        let cur = self.current_batch;
        self.entries.iter().filter(|(_, e)| e.last_batch < cur).min_by_key(|(_, e)| e.last_tick).map(|(k, _)| *k)
    }

    /// Relocate all surviving live entries densely from offset `0`. Only ever called when
    /// `!self.has_pinned_in_batch`, so no unsubmitted command encoder holds prior offsets.
    fn compact_live_entries(&mut self, queue: &wgpu::Queue) {
        let mut keys: Vec<([u8; 32], u64)> = self.entries.iter().map(|(k, e)| (*k, e.last_tick)).collect();
        keys.sort_by_key(|&(_, tick)| tick);

        let mut next_float = 0u32;
        let mut next_meta = 0u32;
        for (key, _) in keys {
            let Some(entry) = self.entries.get_mut(&key) else {
                continue;
            };
            entry.float_offset = next_float;
            entry.meta_base = next_meta;
            next_float = next_float.saturating_add(entry.float_len);
            next_meta = next_meta.saturating_add(entry.level_count);
        }

        self.used_floats = next_float;
        self.used_metas = next_meta;
        self.free_floats.reset_full(self.cap_floats);
        if next_float > 0 {
            let _ = self.free_floats.alloc(next_float);
        }
        self.free_metas.reset_full(self.cap_metas);
        if next_meta > 0 {
            let _ = self.free_metas.alloc(next_meta);
        }

        // Re-upload all compacted entries into the GPU buffers in queue order.
        let mut ordered_keys: Vec<([u8; 32], u32)> = self.entries.iter().map(|(k, e)| (*k, e.float_offset)).collect();
        ordered_keys.sort_by_key(|&(_, off)| off);
        for (key, _) in ordered_keys {
            if let Some(entry) = self.entries.get(&key) {
                let f_off = entry.float_offset;
                let m_base = entry.meta_base;
                let levels = entry.levels.clone();
                let samples = entry.samples.clone();
                self.upload_entry(queue, f_off, m_base, &levels, &samples);
            }
        }
    }

    fn upload_entry(&mut self, queue: &wgpu::Queue, float_offset: u32, meta_base: u32, rel_levels: &[(u32, u32, u32)], samples: &[f32]) {
        self.scratch_bytes.clear();
        self.scratch_bytes.reserve(samples.len().saturating_mul(4));
        for &v in samples {
            self.scratch_bytes.extend_from_slice(&v.to_le_bytes());
        }
        if !self.scratch_bytes.is_empty() {
            queue.write_buffer(&self.asset_f32_buf, u64::from(float_offset).saturating_mul(4), &self.scratch_bytes);
        }

        self.scratch_bytes.clear();
        self.scratch_bytes.reserve(rel_levels.len().saturating_mul(MIP_META_STRIDE_BYTES));
        for &(rel_off, width, height) in rel_levels {
            let meta = GpuMipMeta { offset: float_offset.saturating_add(rel_off), width, height, _pad: 0 };
            self.scratch_bytes.extend_from_slice(&meta.to_le_bytes());
        }
        if !self.scratch_bytes.is_empty() {
            queue.write_buffer(&self.mip_meta_buf, u64::from(meta_base).saturating_mul(MIP_META_STRIDE_BYTES as u64), &self.scratch_bytes);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use photocraft_paint::GrayTile;

    fn key_for(id: u8) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = id;
        k[31] = id.wrapping_mul(31).wrapping_add(7);
        k
    }

    fn make_pattern(w: usize, h: usize, fill: f32) -> PatternImage {
        PatternImage { width: w, height: h, data: vec![fill; w * h] }
    }

    #[test]
    fn asset_pool_lru_eviction_and_batch_pinning_never_overwrite_pinned() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        // Tight cap: 64 floats (256 B) and 8 meta entries.
        let mut pool = GpuBrushAssetPool::new_with_capacity(&rs.device, 256, 8);
        assert_eq!(pool.cap_floats(), 64);

        // Batch 1: insert two 4x4 (16-float) patterns + one 4x4 tip mip pyramid (16+4+1 = 21 floats).
        pool.begin_batch();
        let p1 = make_pattern(4, 4, 0.25);
        let p2 = make_pattern(4, 4, 0.50);
        let tip = Mips::new(&GrayTile::from_fn(4, 4, |x, y| ((x + y) as f32) / 6.0));
        let m1 = pool.ensure_pattern(&rs.device, &rs.queue, key_for(1), &p1).unwrap();
        let m2 = pool.ensure_pattern(&rs.device, &rs.queue, key_for(2), &p2).unwrap();
        let m3 = pool.ensure_tip_mips(&rs.device, &rs.queue, key_for(3), &tip).unwrap();
        assert_eq!(pool.level_count(key_for(3)), Some(3));
        assert_eq!(pool.mip_meta_index(key_for(3), 0), Some(m3));
        assert_eq!(pool.mip_meta_index(key_for(3), 2), Some(m3 + 2));
        assert_eq!(pool.mip_meta_index(key_for(3), 3), None);
        assert_eq!(pool.used_floats(), 16 + 16 + 21);

        // Still in batch 1: all three entries are pinned, so a 32-float pattern cannot evict them.
        let p4 = make_pattern(8, 4, 0.75);
        assert!(pool.ensure_pattern(&rs.device, &rs.queue, key_for(4), &p4).is_none());
        assert_eq!(pool.mip_meta_index(key_for(1), 0), Some(m1));
        assert_eq!(pool.mip_meta_index(key_for(2), 0), Some(m2));
        assert_eq!(pool.mip_meta_index(key_for(3), 0), Some(m3));

        // Batch 2: touch key 1 (now pinned in batch 2); insert p4 (32 floats) -> evicts key 2 and/or key 3,
        // NEVER evicting pinned key 1 and NEVER moving key 1's meta index.
        pool.begin_batch();
        assert_eq!(pool.ensure_pattern(&rs.device, &rs.queue, key_for(1), &p1), Some(m1));
        let m4 = pool.ensure_pattern(&rs.device, &rs.queue, key_for(4), &p4).unwrap();
        assert_eq!(pool.mip_meta_index(key_for(1), 0), Some(m1));
        assert_eq!(pool.mip_meta_index(key_for(4), 0), Some(m4));
        assert!(pool.mip_meta_index(key_for(2), 0).is_none());

        // Batch 3: fragmentation compaction test when nothing is pinned yet.
        // Insert a 40-float pattern (requires compacting remaining live gap after evicting oldest).
        pool.begin_batch();
        let p5 = make_pattern(8, 5, 0.90);
        let m5 = pool.ensure_pattern(&rs.device, &rs.queue, key_for(5), &p5).unwrap();
        assert_eq!(pool.mip_meta_index(key_for(5), 0), Some(m5));
        assert!(pool.used_floats() <= pool.cap_floats());

        // Single asset larger than entire cap returns None safely without panicking.
        let huge = make_pattern(16, 16, 1.0);
        assert!(pool.ensure_pattern(&rs.device, &rs.queue, key_for(9), &huge).is_none());

        pool.clear();
        assert_eq!(pool.live_entry_count(), 0);
        assert_eq!(pool.used_floats(), 0);

        rs.queue.submit([]);
        assert!(health.wait(&rs.device, None), "{:?}", health.fault());
    }
}
