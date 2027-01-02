//! GPU live brush engine (`PERF-09B`) eliminating synchronous UI-thread pixel loops and
//! `ensure_lod` freezes on `154–500 px` live strokes (`Filbert Paint`, `Canvas Texture`, `Rake`,
//! etc.) across single and multi-stroke `LiveTileBrushRing` (`SKIP24-02`) interactions.
//!
//! Lazily allocates a bounded persistent GPU `live_accum` pool (`16` tiles desktop / `6` tiles
//! conservative, plus lazy `live_col` only when `STROKE_FLAG_PER_DAB_COLOR` is active), stamps
//! ONLY newly committed delta dabs in Pass L1 (`cs_live_stamp_committed`), evaluates ephemeral
//! smoothing tail dabs + direct `PerLayerTileAtlas` static/coarse/ring base compositing in Pass L2
//! (`cs_live_finalize_and_composite`), and copies aligned RGBA8 directly into `SlotOrigin::Dynamic`
//! inside the frame's single `CommandEncoder`. Releases its GPU pools automatically after 120 idle
//! frames or on scope reset / `Fault::Lost`.

use std::collections::BTreeMap;

use eframe::wgpu;
use photocraft_engine::scene::StrokeId;
use photocraft_engine::scene::spatial::{TILE_PHYSICAL, TileKey};
use photocraft_engine::world_brush::{
    GpuLiveDeltaOutcome, LiveTileBrush, MAX_GPU_DABS_PER_TILE_CONSERVATIVE, MAX_GPU_DABS_PER_TILE_DESKTOP, STROKE_LIVE_ACCUM_ONLY, STROKE_PER_DAB_COLOR,
    tile_dither_world_origin_u32x4,
};

use super::Result;
use super::atlas::{PageLayout, SlotAddress, copy_aligned_buffer_to_atlas_slot};
use super::brush_assets::GpuBrushAssetPool;
use super::brush_baker::prepare_stroke_into;
use super::brush_shader::{
    GPU_NONE_INDEX, GpuBrushPipelines, GpuDab, GpuLiveCompositeParams, GpuStrokeParams, GpuTileScratchPool, LIVE_BASE_COARSE_BILINEAR,
    LIVE_BASE_COARSE_NEAREST, LIVE_BASE_EMPTY, LIVE_BASE_EXACT_SLOT, TILE_PIXELS, pack_flags_lod_layer,
};

/// Persistent GPU live-accum pool slot capacity (`48` desktop = `51.9 MiB` lazily allocated
/// only during active live strokes, auto-freed to `0 B` after `120` idle frames; `12` conservative
/// = `13.0 MiB`). Sized to cover full `1280×720` / `1920×1080` `500 px` multi-stroke rings with
/// zero `FallbackCpu` spills.
pub(crate) const LIVE_ACCUM_SLOTS_DESKTOP: u32 = 48;
pub(crate) const LIVE_ACCUM_SLOTS_CONSERVATIVE: u32 = 12;

/// Idle frames without any active live brush before lazily allocated GPU live buffers are released.
pub(crate) const LIVE_IDLE_RELEASE_FRAMES: u32 = 120;

const LIVE_SLOT_BYTES: u64 = (TILE_PIXELS as u64) * 16;

/// Resolved static or prior-ring base inside `PerLayerTileAtlas` for Pass L2 compositing.
#[derive(Clone, Copy, Debug)]
pub(crate) enum GpuLiveBase {
    /// Verified empty transparent base (`[0, 0, 0, 0]`).
    Empty,
    /// Exact same-LOD slot inside `PerLayerTileAtlas`.
    ExactSlot(u32),
    /// Coarse ancestor slot inside `PerLayerTileAtlas` sampled across `sub_px = [u0, v0, u1, v1]` in `[0..260]`.
    CoarseAncestor { slot: u32, sub_px: [f32; 4], nearest: bool },
}

impl GpuLiveBase {
    /// Compute the exact physical sub-rect `[u0, v0, u1, v1]` in `[0.0 .. 260.0]` for `target`
    /// inside an ancestor tile `ancestor` (`ancestor.lod > target.lod`).
    pub(crate) fn coarse_sub_px(target: TileKey, ancestor: TileKey) -> Option<[f32; 4]> {
        if ancestor.lod <= target.lod {
            return None;
        }
        let t_rect = target.physical_rect();
        let a_rect = ancestor.physical_rect();
        let aw = (a_rect.max_x.saturating_sub(a_rect.min_x)) as f64;
        let ah = (a_rect.max_y.saturating_sub(a_rect.min_y)) as f64;
        if aw <= 0.0 || ah <= 0.0 {
            return None;
        }
        let side = f64::from(TILE_PHYSICAL);
        let u0 = ((t_rect.min_x - a_rect.min_x) as f64 / aw * side) as f32;
        let v0 = ((t_rect.min_y - a_rect.min_y) as f64 / ah * side) as f32;
        let u1 = ((t_rect.max_x - a_rect.min_x) as f64 / aw * side) as f32;
        let v1 = ((t_rect.max_y - a_rect.min_y) as f64 / ah * side) as f32;
        if ![u0, v0, u1, v1].iter().all(|v| v.is_finite()) || u0 >= u1 || v0 >= v1 {
            return None;
        }
        if u0 < -0.5 || v0 < -0.5 || u1 > (TILE_PHYSICAL as f32) + 0.5 || v1 > (TILE_PHYSICAL as f32) + 0.5 {
            return None;
        }
        Some([
            u0.clamp(0.0, TILE_PHYSICAL as f32),
            v0.clamp(0.0, TILE_PHYSICAL as f32),
            u1.clamp(0.0, TILE_PHYSICAL as f32),
            v1.clamp(0.0, TILE_PHYSICAL as f32),
        ])
    }
}

#[derive(Clone, Copy, Debug)]
struct TileAppliedCursor {
    lod_epoch: u64,
    applied_committed: usize,
    applied_duals: usize,
    applied_tail_rev: u64,
    had_tail: bool,
}

#[derive(Clone, Copy, Debug)]
struct LiveSlotEntry {
    pool_slot: u32,
    lod_epoch: u64,
    applied_committed: usize,
    applied_duals: usize,
    applied_tail_rev: u64,
    had_tail: bool,
    last_frame: u64,
}

struct PreparedLiveStamp {
    pool_slot: u32,
    needs_clear: bool,
    per_dab_color: bool,
    stroke: GpuStrokeParams,
    dabs: Vec<GpuDab>,
}

struct PreparedLiveFinalize {
    /// Chronological step index on this tile (`0` reads static/coarse base; `k >= 1` reads `dst_atlas_slot` written by step `k - 1`).
    chain_step: usize,
    base: GpuLiveBase,
    live_accum_slot: u32,
    dst_atlas_slot: u32,
    stroke: GpuStrokeParams,
    tail_dabs: Vec<GpuDab>,
    aliased: bool,
    lod: u8,
    layer: u8,
    base_wx: [u32; 4],
    base_wy: [u32; 4],
}

/// Outcome of staging one tile's chronological local brush ring onto the GPU live engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GpuLiveTileStage {
    /// Zero active strokes touched this tile.
    NoOp,
    /// All active strokes on this tile were staged for GPU Pass L1/L2 inside this frame's encoder.
    Staged,
    /// At least one stroke on this tile hit a GPU precision/budget/pool fallback; caller runs CPU path.
    FallbackCpu,
}

/// Lazily allocated GPU live brush engine (`PERF-09B`).
pub(crate) struct GpuLiveBrushEngine {
    conservative: bool,
    pool_slots: u32,
    live_accum: Option<wgpu::Buffer>,
    live_col: Option<wgpu::Buffer>,
    entries: BTreeMap<(StrokeId, TileKey), LiveSlotEntry>,
    /// Per-`(stroke, tile)` applied dab cursor retained even if the GPU `live_accum` slot is
    /// evicted, preventing untouched resident `Dynamic` tiles from cascade-evicting on huge strokes.
    tile_cursors: BTreeMap<(StrokeId, TileKey), TileAppliedCursor>,
    occupied: Vec<Option<(StrokeId, TileKey)>>,
    queued_stamps: Vec<PreparedLiveStamp>,
    queued_finalizes: Vec<PreparedLiveFinalize>,
    idle_frames: u32,
    had_live_this_frame: bool,
    pub(crate) stamped_tiles_total: u64,
    pub(crate) stamped_dabs_total: u64,
}

impl GpuLiveBrushEngine {
    pub(crate) fn new(conservative: bool) -> Self {
        let pool_slots = if conservative { LIVE_ACCUM_SLOTS_CONSERVATIVE } else { LIVE_ACCUM_SLOTS_DESKTOP };
        Self {
            conservative,
            pool_slots,
            live_accum: None,
            live_col: None,
            entries: BTreeMap::new(),
            tile_cursors: BTreeMap::new(),
            occupied: vec![None; pool_slots as usize],
            queued_stamps: Vec::new(),
            queued_finalizes: Vec::new(),
            idle_frames: 0,
            had_live_this_frame: false,
            stamped_tiles_total: 0,
            stamped_dabs_total: 0,
        }
    }

    /// Begin a new interactive frame; clears per-frame staged passes and retires idle buffers
    /// once `LIVE_IDLE_RELEASE_FRAMES` consecutive frames have zero active live brushes.
    pub(crate) fn begin_frame(&mut self, has_any_live_brushes: bool) {
        self.queued_stamps.clear();
        self.queued_finalizes.clear();
        if has_any_live_brushes {
            self.idle_frames = 0;
            self.had_live_this_frame = true;
        } else {
            self.had_live_this_frame = false;
            if self.live_accum.is_some() || self.live_col.is_some() || !self.entries.is_empty() {
                self.idle_frames = self.idle_frames.saturating_add(1);
                if self.idle_frames >= LIVE_IDLE_RELEASE_FRAMES {
                    self.release_gpu_pools();
                }
            }
        }
    }

    /// Prune slot entries for strokes that have aged out of `LiveTileBrushRing`.
    pub(crate) fn retain_active_strokes(&mut self, active_ids: &[StrokeId]) {
        self.tile_cursors.retain(|(sid, _), _| active_ids.contains(sid));
        if self.entries.is_empty() {
            return;
        }
        let mut drop_keys = Vec::new();
        for &(sid, tile) in self.entries.keys() {
            if !active_ids.contains(&sid) {
                drop_keys.push((sid, tile));
            }
        }
        for key in drop_keys {
            if let Some(removed) = self.entries.remove(&key)
                && let Some(slot) = self.occupied.get_mut(removed.pool_slot as usize)
                && *slot == Some(key)
            {
                *slot = None;
            }
        }
    }

    pub(crate) fn has_queued(&self) -> bool {
        !self.queued_stamps.is_empty() || !self.queued_finalizes.is_empty()
    }

    #[inline]
    fn max_dabs_per_tile(&self) -> usize {
        if self.conservative { MAX_GPU_DABS_PER_TILE_CONSERVATIVE } else { MAX_GPU_DABS_PER_TILE_DESKTOP }
    }

    /// Fast check whether ANY stroke in `chronological_brushes` has new committed dabs, tail
    /// changes, or a new `lod_epoch` touching `tile`. If `false` (and `base` hasn't changed),
    /// the caller can reuse the resident `Dynamic` atlas slot with ZERO GPU compute work!
    pub(crate) fn tile_needs_restamp(&mut self, tile: TileKey, chronological_brushes: &mut [&mut LiveTileBrush]) -> Result<bool> {
        for lb in chronological_brushes.iter_mut() {
            let key = (lb.stroke_id(), tile);
            let Some(cursor) = self.tile_cursors.get(&key).copied() else {
                return Ok(true);
            };
            if cursor.lod_epoch != lb.lod_epoch() {
                return Ok(true);
            }
            if lb
                .tile_has_gpu_updates(tile, cursor.applied_committed, cursor.applied_duals, cursor.applied_tail_rev, cursor.had_tail)
                .map_err(|e| e.to_string())?
            {
                return Ok(true);
            }
            // Even when no new dabs hit this tile, advance the applied cursors so future checks
            // remain O(delta) and never re-stamp untouched tiles even after GPU slot eviction.
            let (next_c, next_d) = lb.committed_dab_counts();
            if let Some(c_mut) = self.tile_cursors.get_mut(&key) {
                c_mut.applied_committed = next_c;
                c_mut.applied_duals = next_d;
                c_mut.applied_tail_rev = lb.tail_rev();
            }
            if let Some(e_mut) = self.entries.get_mut(&key) {
                e_mut.applied_committed = next_c;
                e_mut.applied_duals = next_d;
                e_mut.applied_tail_rev = lb.tail_rev();
            }
        }
        Ok(false)
    }

    /// Stage one or more chronologically ordered local strokes (`LiveTileBrushRing`) on `(layer_id, tile)`
    /// for GPU Pass L1 (`cs_live_stamp_committed`) + Pass L2 (`cs_live_finalize_and_composite`)
    /// writing directly into `dst_atlas_slot` (`SlotOrigin::Dynamic`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stage_tile_chain(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        asset_pool: &mut GpuBrushAssetPool,
        layer_id: u8,
        tile: TileKey,
        frame: u64,
        all_aliased: bool,
        static_base: GpuLiveBase,
        dst_atlas_slot: u32,
        chronological_brushes: &[&LiveTileBrush],
    ) -> Result<GpuLiveTileStage> {
        if chronological_brushes.is_empty() {
            return Ok(GpuLiveTileStage::NoOp);
        }

        let max_dabs = self.max_dabs_per_tile();
        let (base_wx, base_wy) = tile_dither_world_origin_u32x4(tile);

        // Stage everything transactionally into temporary vectors so a `FallbackCpu` on stroke #2
        // leaves `self.entries`, `self.queued_stamps`, and `self.queued_finalizes` completely clean!
        struct PendingUpdate {
            key: (StrokeId, TileKey),
            entry: LiveSlotEntry,
        }
        let mut local_stamps: Vec<PreparedLiveStamp> = Vec::new();
        let mut local_finalizes: Vec<PreparedLiveFinalize> = Vec::new();
        let mut local_updates: Vec<PendingUpdate> = Vec::new();
        let mut temp_claimed_slots: Vec<(u32, (StrokeId, TileKey))> = Vec::new();
        let mut chain_step = 0usize;

        for lb in chronological_brushes {
            let sid = lb.stroke_id();
            let entry_key = (sid, tile);
            let existing = self.entries.get(&entry_key).copied();
            let reset_needed = existing.is_none_or(|e| e.lod_epoch != lb.lod_epoch());
            let (applied_c, applied_d) = if reset_needed { (0, 0) } else { existing.map_or((0, 0), |e| (e.applied_committed, e.applied_duals)) };

            let outcome = lb.extract_gpu_delta_for_tile(tile, applied_c, applied_d, max_dabs).map_err(|e| e.to_string())?;
            let delta = match outcome {
                GpuLiveDeltaOutcome::Empty => continue,
                GpuLiveDeltaOutcome::FallbackCpu => return Ok(GpuLiveTileStage::FallbackCpu),
                GpuLiveDeltaOutcome::Ready(d) => d,
            };

            let has_committed = delta.next_applied_committed > 0 || delta.next_applied_duals > 0;
            let per_dab_color = (delta.stroke_params.flags & STROKE_PER_DAB_COLOR) != 0;

            let live_accum_slot = if has_committed {
                // Reuse existing pool slot or allocate an unpinned slot (avoiding slots already claimed in this transaction).
                let chosen_slot = if let Some(e) = existing {
                    e.pool_slot
                } else {
                    let Some(slot) = self.find_available_pool_slot(frame, &temp_claimed_slots) else {
                        return Ok(GpuLiveTileStage::FallbackCpu);
                    };
                    temp_claimed_slots.push((slot, entry_key));
                    slot
                };

                let needs_clear = reset_needed;
                if needs_clear || !delta.stroke_params.dabs.is_empty() {
                    let mut stamp_dabs = Vec::with_capacity(delta.stroke_params.dabs.len());
                    let Some(stamp_params) = prepare_stroke_into(
                        &delta.stroke_params,
                        &delta.stroke_params.dabs,
                        chosen_slot,
                        STROKE_LIVE_ACCUM_ONLY,
                        asset_pool,
                        device,
                        queue,
                        &mut stamp_dabs,
                    ) else {
                        return Ok(GpuLiveTileStage::FallbackCpu);
                    };
                    local_stamps.push(PreparedLiveStamp { pool_slot: chosen_slot, needs_clear, per_dab_color, stroke: stamp_params, dabs: stamp_dabs });
                }

                local_updates.push(PendingUpdate {
                    key: entry_key,
                    entry: LiveSlotEntry {
                        pool_slot: chosen_slot,
                        lod_epoch: delta.lod_epoch,
                        applied_committed: delta.next_applied_committed,
                        applied_duals: delta.next_applied_duals,
                        applied_tail_rev: delta.tail_rev,
                        had_tail: !delta.tail_dabs.is_empty(),
                        last_frame: frame,
                    },
                });
                chosen_slot
            } else {
                GPU_NONE_INDEX
            };

            let mut tail_dabs = Vec::with_capacity(delta.tail_dabs.len());
            let Some(fin_params) = prepare_stroke_into(&delta.stroke_params, &delta.tail_dabs, 0, 0, asset_pool, device, queue, &mut tail_dabs) else {
                return Ok(GpuLiveTileStage::FallbackCpu);
            };
            let step_base = if chain_step == 0 { static_base } else { GpuLiveBase::ExactSlot(dst_atlas_slot) };
            local_finalizes.push(PreparedLiveFinalize {
                chain_step,
                base: step_base,
                live_accum_slot,
                dst_atlas_slot,
                stroke: fin_params,
                tail_dabs,
                aliased: all_aliased,
                lod: tile.lod,
                layer: layer_id,
                base_wx,
                base_wy,
            });
            chain_step = chain_step.saturating_add(1);
        }

        if local_finalizes.is_empty() {
            return Ok(GpuLiveTileStage::NoOp);
        }

        // Commit transaction atomically.
        for upd in local_updates {
            let slot_idx = upd.entry.pool_slot as usize;
            if let Some(prev_key) = self.occupied.get(slot_idx).copied().flatten()
                && prev_key != upd.key
            {
                self.entries.remove(&prev_key);
            }
            if let Some(occ) = self.occupied.get_mut(slot_idx) {
                *occ = Some(upd.key);
            }
            self.tile_cursors.insert(
                upd.key,
                TileAppliedCursor {
                    lod_epoch: upd.entry.lod_epoch,
                    applied_committed: upd.entry.applied_committed,
                    applied_duals: upd.entry.applied_duals,
                    applied_tail_rev: upd.entry.applied_tail_rev,
                    had_tail: upd.entry.had_tail,
                },
            );
            self.entries.insert(upd.key, upd.entry);
        }

        let new_dabs: usize = local_stamps.iter().map(|s| s.dabs.len()).sum::<usize>() + local_finalizes.iter().map(|f| f.tail_dabs.len()).sum::<usize>();
        self.stamped_tiles_total = self.stamped_tiles_total.saturating_add(1);
        self.stamped_dabs_total = self.stamped_dabs_total.saturating_add(new_dabs as u64);
        self.queued_stamps.extend(local_stamps);
        self.queued_finalizes.extend(local_finalizes);
        self.had_live_this_frame = true;
        Ok(GpuLiveTileStage::Staged)
    }

    fn find_available_pool_slot(&self, frame: u64, temp_claimed: &[(u32, (StrokeId, TileKey))]) -> Option<u32> {
        let is_claimed = |slot: u32| temp_claimed.iter().any(|&(s, _)| s == slot);
        for (idx, occ) in self.occupied.iter().enumerate() {
            let slot = idx as u32;
            if occ.is_none() && !is_claimed(slot) {
                return Some(slot);
            }
        }
        // Evict oldest LRU slot not touched on `frame`.
        let mut best: Option<(u64, u32)> = None;
        for (idx, occ) in self.occupied.iter().enumerate() {
            let slot = idx as u32;
            if is_claimed(slot) {
                continue;
            }
            let Some(key) = occ else { continue };
            let last_frame = self.entries.get(key).map_or(0, |e| e.last_frame);
            if last_frame >= frame {
                continue;
            }
            if best.is_none_or(|(bf, _)| last_frame < bf) {
                best = Some((last_frame, slot));
            }
        }
        best.map(|(_, slot)| slot)
    }

    /// Encode all staged live brush Pass L1 (`cs_live_stamp_committed`) and Pass L2
    /// (`cs_live_finalize_and_composite`) wave chains into the frame's shared `CommandEncoder`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_queued_into(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipelines: &GpuBrushPipelines,
        asset_pool: &GpuBrushAssetPool,
        scratch: &GpuTileScratchPool,
        atlas_layout: PageLayout,
        atlas_texture: &wgpu::Texture,
        atlas_array_view: &wgpu::TextureView,
    ) -> Result<()> {
        if self.queued_stamps.is_empty() && self.queued_finalizes.is_empty() {
            return Ok(());
        }

        let stamps = std::mem::take(&mut self.queued_stamps);
        let finalizes = std::mem::take(&mut self.queued_finalizes);

        let needs_accum = stamps.iter().any(|_| true) || finalizes.iter().any(|f| f.live_accum_slot != GPU_NONE_INDEX);
        let needs_col = stamps.iter().any(|s| s.per_dab_color)
            || finalizes.iter().any(|f| f.live_accum_slot != GPU_NONE_INDEX && (f.stroke.flags & STROKE_PER_DAB_COLOR) != 0);

        if needs_accum && self.live_accum.is_none() {
            self.live_accum = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("world brush live accum pool"),
                size: u64::from(self.pool_slots).saturating_mul(LIVE_SLOT_BYTES),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        if needs_col && self.live_col.is_none() {
            self.live_col = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("world brush live per-dab color pool"),
                size: u64::from(self.pool_slots).saturating_mul(LIVE_SLOT_BYTES),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }

        let live_accum_ref = self.live_accum.as_ref().unwrap_or(&scratch.dummy_storage);
        let live_col_ref = self.live_col.as_ref();

        // 1. Zero freshly allocated or `lod_epoch`-reset live accum slots before Pass L1.
        for s in &stamps {
            if s.needs_clear {
                let off = u64::from(s.pool_slot).saturating_mul(LIVE_SLOT_BYTES);
                if let Some(buf) = self.live_accum.as_ref() {
                    encoder.clear_buffer(buf, off, Some(LIVE_SLOT_BYTES));
                }
                if s.per_dab_color
                    && let Some(col_buf) = self.live_col.as_ref()
                {
                    encoder.clear_buffer(col_buf, off, Some(LIVE_SLOT_BYTES));
                }
            }
        }

        // 2. Pass L1: batched `cs_live_stamp_committed` across all dirty slots with new delta dabs.
        let mut batch_strokes: Vec<GpuStrokeParams> = Vec::new();
        let mut batch_dabs: Vec<GpuDab> = Vec::new();
        for mut s in stamps {
            if s.dabs.is_empty() {
                continue;
            }
            let Ok(start) = u32::try_from(batch_dabs.len()) else {
                return Err("GPU live stamp dab offset overflow".into());
            };
            s.stroke.dab_start = start;
            batch_dabs.extend(s.dabs);
            batch_strokes.push(s.stroke);
        }
        if !batch_strokes.is_empty() {
            pipelines.encode_live_stamp_committed(device, encoder, asset_pool, scratch, live_accum_ref, live_col_ref, &batch_strokes, &batch_dabs)?;
        }

        // 3. Pass L2: execute chronologically by `chain_step` wave (Wave 0 -> copy -> Wave 1 -> copy),
        //    chunked by `scratch.slot_count()` so `scratch.packed_rgba8` is reused with 0 extra VRAM.
        let max_step = finalizes.iter().map(|f| f.chain_step).max().unwrap_or(0);
        let chunk_cap = (scratch.slot_count() as usize).max(1);

        for step in 0..=max_step {
            let step_items: Vec<&PreparedLiveFinalize> = finalizes.iter().filter(|f| f.chain_step == step).collect();
            for chunk in step_items.chunks(chunk_cap) {
                let mut pairs: Vec<(GpuStrokeParams, GpuLiveCompositeParams)> = Vec::with_capacity(chunk.len());
                let mut chunk_tail_dabs: Vec<GpuDab> = Vec::new();
                let mut copies: Vec<(u32, SlotAddress)> = Vec::with_capacity(chunk.len());

                for (out_idx, item) in chunk.iter().enumerate() {
                    let out_slot = out_idx as u32;
                    let Ok(tail_start) = u32::try_from(chunk_tail_dabs.len()) else {
                        return Err("GPU live tail dab offset overflow".into());
                    };
                    let mut st = item.stroke;
                    st.dab_start = tail_start;
                    st.dab_count = u32::try_from(item.tail_dabs.len()).unwrap_or(0);
                    chunk_tail_dabs.extend_from_slice(&item.tail_dabs);

                    let (base_mode, base_slice, base_origin_x, base_origin_y, base_sub_px) = match item.base {
                        GpuLiveBase::Empty => (LIVE_BASE_EMPTY, 0, 0, 0, [0.0; 4]),
                        GpuLiveBase::ExactSlot(slot) => {
                            let addr = atlas_layout.slot_address(slot);
                            (LIVE_BASE_EXACT_SLOT, addr.slice, addr.origin_x, addr.origin_y, [0.0; 4])
                        }
                        GpuLiveBase::CoarseAncestor { slot, sub_px, nearest } => {
                            let addr = atlas_layout.slot_address(slot);
                            let mode = if nearest { LIVE_BASE_COARSE_NEAREST } else { LIVE_BASE_COARSE_BILINEAR };
                            (mode, addr.slice, addr.origin_x, addr.origin_y, sub_px)
                        }
                    };
                    let comp = GpuLiveCompositeParams {
                        base_mode,
                        base_slice,
                        base_origin_x,
                        base_origin_y,
                        base_sub_px,
                        live_accum_slot: item.live_accum_slot,
                        out_rgba8_slot: out_slot,
                        flags_lod_layer: pack_flags_lod_layer(item.aliased, item.lod, item.layer),
                        _pad: 0,
                        base_wx: item.base_wx,
                        base_wy: item.base_wy,
                    };
                    pairs.push((st, comp));
                    copies.push((out_slot, atlas_layout.slot_address(item.dst_atlas_slot)));
                }

                pipelines.encode_live_finalize_and_composite(
                    device,
                    encoder,
                    asset_pool,
                    scratch,
                    live_accum_ref,
                    live_col_ref,
                    atlas_array_view,
                    &scratch.packed_rgba8,
                    &pairs,
                    &chunk_tail_dabs,
                )?;

                for (out_slot, dst_addr) in copies {
                    copy_aligned_buffer_to_atlas_slot(encoder, &scratch.packed_rgba8, scratch.rgba8_slot_byte_offset(out_slot), atlas_texture, dst_addr);
                }
            }
        }

        Ok(())
    }

    pub(crate) fn reset_scope(&mut self) {
        self.release_gpu_pools();
    }

    pub(crate) fn release_gpu_pools(&mut self) {
        self.live_accum = None;
        self.live_col = None;
        self.entries.clear();
        self.tile_cursors.clear();
        self.occupied.fill(None);
        self.queued_stamps.clear();
        self.queued_finalizes.clear();
        self.idle_frames = 0;
        self.had_live_this_frame = false;
    }

    pub(crate) fn vram_bytes(&self) -> u64 {
        let a = self.live_accum.as_ref().map_or(0, wgpu::Buffer::size);
        let c = self.live_col.as_ref().map_or(0, wgpu::Buffer::size);
        a.saturating_add(c)
    }

    #[cfg(test)]
    pub(crate) fn resident_entry_count(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::komaphone_world_gpu::atlas::{AtlasConfig, initialize_tile_atlas_texture};
    use crate::komaphone_world_gpu::brush_shader::{GpuBrushCapabilities, GpuTileScratchPool};
    use photocraft_engine::{
        paint::{BrushSettings, presets},
        scene::{CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId, brush::BrushBlendMode, spatial::TileKey},
        world_brush::{LiveTileBrush, to_stroke_brush},
        world_tiles::{LayerTileKey, compose::composite_live_brush_onto_layer_rgba8},
    };

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    fn readback_atlas_tile(device: &wgpu::Device, queue: &wgpu::Queue, tex: &wgpu::Texture, addr: SlotAddress) -> Vec<u8> {
        let side = TILE_PHYSICAL;
        let row = crate::komaphone_world_gpu::geometry::ALIGNED_ROW_BYTES;
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live test readback"),
            size: u64::from(row) * u64::from(side),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("live test copy") });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: addr.origin_x, y: addr.origin_y, z: addr.slice },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(side) } },
            wgpu::Extent3d { width: side, height: side, depth_or_array_layers: 1 },
        );
        queue.submit([enc.finish()]);
        buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        let view = buf.slice(..).get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((side * side * 4) as usize);
        for y in 0..side {
            let off = (y * row) as usize;
            out.extend_from_slice(&view[off..off + (side * 4) as usize]);
        }
        out
    }

    #[test]
    fn gpu_live_brush_incremental_sweep_ensure_lod_and_idle_release() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let caps = GpuBrushCapabilities::detect(&rs.device, &rs.adapter.get_info());
        if !caps.supported {
            return;
        }
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        // Giant 220 px Filbert Paint sweep across tile (94, 0, 0) in 3 incremental pointer chunks.
        let mut b: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Filbert Paint").unwrap().brush;
        b.size = 220.0;
        b.color = [0.85, 0.28, 0.16, 0.85];
        b.opacity = 0.85;
        b.smoothing.enabled = false;
        b.seed = 42;
        let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
        sb.mode = BrushBlendMode::Normal;
        let cid = CanvasId::new(&hex(0x1101)).unwrap();
        let author = OwnerId::new(&hex(0x1102)).unwrap();
        let mut stroke = Stroke {
            id: StrokeId::new(&hex(0x1103)).unwrap(),
            canvas: cid,
            owner: author,
            revision: 0,
            anchor: RegionKey::default(),
            points: vec![[32.0, 48.0], [96.0, 92.0]],
            width: 220.0,
            color: Srgba { rgba: [0.85, 0.28, 0.16, 0.85] },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(sb)),
            samples: None,
            layer: 0,
        };

        let tile94 = TileKey::new(94, 0, 0).unwrap();
        let mut live = LiveTileBrush::new(&stroke, 94).unwrap();

        let atlas_cfg = AtlasConfig::desktop(8192, 256);
        let (atlas_tex, atlas_view) = initialize_tile_atlas_texture(&rs.device, &rs.queue, atlas_cfg.layout, atlas_cfg.initial_pages, "live test atlas");
        let pipelines = GpuBrushPipelines::new(&rs.device);
        let mut assets = GpuBrushAssetPool::new(&rs.device, false);
        let scratch = GpuTileScratchPool::new(&rs.device, false);
        let mut engine = GpuLiveBrushEngine::new(false);
        assert_eq!(engine.vram_bytes(), 0, "live buffers must be lazily allocated");

        let point_steps = [
            vec![[32.0, 48.0], [96.0, 92.0]],
            vec![[32.0, 48.0], [96.0, 92.0], [164.0, 148.0]],
            vec![[32.0, 48.0], [96.0, 92.0], [164.0, 148.0], [218.0, 204.0]],
        ];
        for (frame_idx, pts) in point_steps.iter().enumerate() {
            stroke.points = pts.clone();
            live.sync_points(&stroke.points, None).unwrap();
            engine.begin_frame(true);
            assets.begin_batch();
            let staged =
                engine.stage_tile_chain(&rs.device, &rs.queue, &mut assets, 0, tile94, frame_idx as u64 + 1, false, GpuLiveBase::Empty, 0, &[&live]).unwrap();
            assert_eq!(staged, GpuLiveTileStage::Staged);

            let mut enc = rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("live step") });
            engine.encode_queued_into(&rs.device, &mut enc, &pipelines, &assets, &scratch, atlas_cfg.layout, &atlas_tex, &atlas_view).unwrap();
            rs.queue.submit([enc.finish()]);
            assert!(health.wait(&rs.device, None), "{:?}", health.fault());
        }
        assert!(engine.vram_bytes() > 0);
        assert_eq!(engine.resident_entry_count(), 1);

        // Compare incremental GPU live result against CPU live oracle on exact same stroke!
        let gpu_rgba = readback_atlas_tile(&rs.device, &rs.queue, &atlas_tex, atlas_cfg.layout.slot_address(0));
        let cpu_rgba = composite_live_brush_onto_layer_rgba8(LayerTileKey::new(tile94, 0), &stroke, None, None, false).unwrap().unwrap();
        let max_diff = gpu_rgba.iter().zip(cpu_rgba.iter()).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0);
        assert!(max_diff <= 2, "incremental GPU live Filbert Paint vs CPU oracle max_diff={max_diff} > 2 LSB");

        // Test `ensure_lod_gpu(93)` mid-stroke re-stamp on GPU!
        live.ensure_lod_gpu(93);
        let tile93 = TileKey::new(93, 0, 0).unwrap();
        engine.begin_frame(true);
        assets.begin_batch();
        let staged_93 = engine.stage_tile_chain(&rs.device, &rs.queue, &mut assets, 0, tile93, 10, false, GpuLiveBase::Empty, 1, &[&live]).unwrap();
        assert_eq!(staged_93, GpuLiveTileStage::Staged);
        let mut enc = rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("live lod93") });
        engine.encode_queued_into(&rs.device, &mut enc, &pipelines, &assets, &scratch, atlas_cfg.layout, &atlas_tex, &atlas_view).unwrap();
        rs.queue.submit([enc.finish()]);
        assert!(health.wait(&rs.device, None), "{:?}", health.fault());

        let gpu_93 = readback_atlas_tile(&rs.device, &rs.queue, &atlas_tex, atlas_cfg.layout.slot_address(1));
        let cpu_93 = composite_live_brush_onto_layer_rgba8(LayerTileKey::new(tile93, 0), &stroke, None, None, false).unwrap().unwrap();
        let max_diff_93 = gpu_93.iter().zip(cpu_93.iter()).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0);
        assert!(max_diff_93 <= 2, "ensure_lod_gpu(93) GPU live vs CPU oracle max_diff={max_diff_93} > 2 LSB");

        // Verify lazy idle release after LIVE_IDLE_RELEASE_FRAMES frames.
        for _ in 0..LIVE_IDLE_RELEASE_FRAMES {
            engine.begin_frame(false);
        }
        assert_eq!(engine.vram_bytes(), 0, "idle live GPU buffers must release automatically");
        assert_eq!(engine.resident_entry_count(), 0);
    }

    #[test]
    fn gpu_live_brush_multi_stroke_ring_chain_and_alpha_lock_empty_skip_parity() {
        use crate::komaphone_world_gpu::atlas::LayerTileSlotKey;
        use crate::komaphone_world_gpu::compositor_shader::LayerStackSpec;
        use crate::komaphone_world_gpu::tests::readback;
        use crate::komaphone_world_gpu::{InteractivePresentParams, PendingUpload, WorldGpu};
        use photocraft_engine::scene::{
            Viewport, coordinates,
            shared::{AcceptedOp, DeviceId, Edit, OpId, SharedStroke, WorldOp, WorldState, media::MediaFrame},
            spatial::visible_tiles,
        };
        use photocraft_engine::world_media::WorldRenderer;
        use photocraft_engine::world_tiles::{RgbaFrame, ScopeKey, TileBudget, WorldTileManager};
        use std::sync::Arc;

        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
        if !gpu.gpu_brush_active() {
            return;
        }

        let cid = CanvasId::new(&hex(0x1201)).unwrap();
        let author = OwnerId::new(&hex(0x1202)).unwrap();
        let dev = DeviceId::new(&hex(0x1203)).unwrap();
        let mut world = WorldState::new(cid, author, "GPU Live Ring Chain".into()).unwrap();

        let make_s = |seed: u128, pts: Vec<[f64; 2]>, size: f32, col: [f32; 4]| {
            let mut b: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").unwrap().brush;
            b.size = size;
            b.color = col;
            b.opacity = col[3];
            b.smoothing.enabled = false;
            b.seed = seed as u64;
            let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
            sb.mode = BrushBlendMode::Normal;
            Stroke {
                id: StrokeId::new(&hex(0x1210 + seed)).unwrap(),
                canvas: cid,
                owner: author,
                revision: 0,
                anchor: RegionKey::default(),
                points: pts,
                width: f64::from(size),
                color: Srgba { rgba: col },
                erase: false,
                preserve_alpha: false,
                brush: Some(Box::new(sb)),
                samples: None,
                layer: 0,
            }
        };

        let base_s = make_s(1, vec![[-200.0, -200.0], [200.0, 200.0]], 260.0, [0.7, 0.7, 0.7, 1.0]);
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev).unwrap();
        world
            .apply(&AcceptedOp {
                revision: rev,
                op: WorldOp {
                    id: OpId::new(&hex(0x1220)).unwrap(),
                    canvas: cid,
                    author,
                    device: dev,
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: base_s },
                },
            })
            .unwrap();
        let renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(1, "https://gpu-live-ring.invalid", author.as_str(), dev.as_str(), cid, None), Arc::clone(renderer.index()));
        let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        for _ in 0..8 {
            gpu.present_interactive(&mut mgr, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr);
            if !gpu.stats.is_refining {
                break;
            }
        }

        // Reversed preview order (`[B, A]`) tests chronological sorting + Wave 0 -> Wave 1 GPU chaining!
        let stroke_a = make_s(2, vec![[-180.0, -140.0], [180.0, -140.0], [180.0, 140.0], [-180.0, 140.0]], 90.0, [0.95, 0.10, 0.10, 0.70]);
        let stroke_b = make_s(3, vec![[-180.0, 140.0], [180.0, -140.0], [-180.0, -140.0], [180.0, 140.0]], 90.0, [0.10, 0.20, 0.95, 0.70]);
        let preview_a = SharedStroke { stroke: stroke_a.clone(), device: dev, visible: true, created_revision: 2, changed_revision: 2, provenance: None };
        let preview_b = SharedStroke { stroke: stroke_b.clone(), device: dev, visible: true, created_revision: 3, changed_revision: 3, provenance: None };
        let previews = vec![preview_b, preview_a];

        let lod = gpu.target_lod(&view, 1.0).unwrap();
        let mut ring_a = LiveTileBrush::new(&stroke_a, lod).unwrap();
        let mut ring_b = LiveTileBrush::new(&stroke_b, lod).unwrap();

        gpu.present_interactive_layers_with_ring(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 0,
                previews: &previews,
                live_tile_brush: Some(&mut ring_a),
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut [&mut ring_b],
            &mut resolve,
        )
        .unwrap();
        assert!(gpu.stats.gpu_live_stamped_tiles >= 4, "must stamp >= 4 tiles on GPU live engine");
        assert!(gpu.stats.gpu_live_stamped_dabs > 0);
        // Verify CPU `prepare_tiles` was skipped completely!
        let vis = visible_tiles(&view, lod, gpu.budget().max_visible_tiles).unwrap();
        for &tile in &vis {
            assert!(ring_a.get_prepared_tile(tile).is_none(), "GPU live path must skip CPU prepare_tiles");
            assert!(ring_b.get_prepared_tile(tile).is_none(), "GPU live path must skip CPU prepare_tiles");
        }
        let gpu_img = readback(&gpu);
        let center = gpu_img[256 * 512 + 256];
        assert!(center[2] > center[0], "later blue stroke B must composite over earlier red stroke A, got {center:?}");

        // Compare against sequential CPU oracle rendered through a separate GPU (`<= 2 LSB`).
        let mut gpu_ref = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::desktop()).unwrap();
        gpu_ref.set_gpu_brush_enabled_for_test(false);
        let mut mgr_ref = WorldTileManager::new(TileBudget::desktop(), None);
        mgr_ref.set_scope(ScopeKey::new(1, "https://gpu-live-ring-ref.invalid", author.as_str(), dev.as_str(), cid, None), Arc::clone(renderer.index()));
        for _ in 0..80 {
            gpu_ref.present_interactive(&mut mgr_ref, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
            if !gpu_ref.stats.is_refining {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        for &tile in &vis {
            let lkey = LayerTileKey::new(tile, 0);
            let base_rgba = mgr_ref.get_valid_layer_tile(lkey).and_then(|c| c.rgba8);
            let step1 = composite_live_brush_onto_layer_rgba8(lkey, &stroke_a, None, base_rgba.as_deref().map(Vec::as_slice), false).unwrap();
            let step2 = composite_live_brush_onto_layer_rgba8(lkey, &stroke_b, None, step1.as_deref(), false).unwrap();
            if let Some(expected) = step2
                && let Some((slot, _)) = gpu_ref.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile, dynamic: false })
            {
                gpu_ref.upload_pending_tiles(&[PendingUpload { slot, rgba8: Arc::new(expected) }]).unwrap();
            }
        }
        gpu_ref.last_rendered_clean_static = false;
        gpu_ref.present_interactive(&mut mgr_ref, &view, 1.0, 0, &[], None, &mut resolve, false).unwrap();
        let ref_img = readback(&gpu_ref);
        let max_diff = gpu_img
            .iter()
            .zip(ref_img.iter())
            .map(|(a, b)| a[0].abs_diff(b[0]).max(a[1].abs_diff(b[1])).max(a[2].abs_diff(b[2])).max(a[3].abs_diff(b[3])))
            .max()
            .unwrap_or(0);
        assert!(max_diff <= 2, "GPU multi-stroke live ring vs CPU sequential oracle max_diff={max_diff} > 2 LSB");

        // Verify GPU Alpha-Lock skips allocating a Dynamic slot on verified empty tiles!
        let mut al_stroke = make_s(4, vec![[-800.0, -800.0], [-700.0, -700.0]], 24.0, [0.2, 0.9, 0.2, 1.0]);
        al_stroke.preserve_alpha = true;
        let far_pt = coordinates::point(&RegionKey::default(), [-750.0, -750.0]).unwrap();
        let far_view = Viewport { camera: coordinates::target(cid, far_pt, 0, 1.0).unwrap(), width: 256, height: 256 };
        let far_lod = gpu.target_lod(&far_view, 1.0).unwrap();
        let mut al_ring = LiveTileBrush::new(&al_stroke, far_lod).unwrap();
        let al_prev = SharedStroke { stroke: al_stroke, device: dev, visible: true, created_revision: 4, changed_revision: 4, provenance: None };
        gpu.present_interactive(&mut mgr, &far_view, 1.0, 0, &[al_prev], Some(&mut al_ring), &mut resolve, false).unwrap();
        let far_vis = visible_tiles(&far_view, far_lod, gpu.budget().max_visible_tiles).unwrap();
        for &t in &far_vis {
            assert!(
                gpu.atlas.peek_slot(LayerTileSlotKey { layer_id: 0, tile: t, dynamic: true }).is_none(),
                "GPU Alpha-Lock on empty tile must not allocate a Dynamic slot"
            );
        }
        assert!(gpu.health.is_ok(), "{:?}", gpu.health.fault());
    }
}
