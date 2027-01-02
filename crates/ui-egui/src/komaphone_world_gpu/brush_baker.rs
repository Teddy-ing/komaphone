//! GPU static per-layer tile baker (`TRL-09-B`) and non-blocking async `MAP_READ` readback ring
//! feeding `WorldTileManager::cpu_cache`, `BakedCheckpointStore` (`TRL-CHK` / `REV-01`), and
//! background `.ktile` disk persistence.
//!
//! Executes inside the frame's single `wgpu::CommandEncoder` (zero extra `queue.submit()` calls),
//! writes directly into `PerLayerTileAtlas` via `copy_aligned_buffer_to_atlas_slot` for Frame-0
//! display, and NEVER calls `PollType::Wait` on interactive UI frames.

use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU8, Ordering};

use eframe::wgpu;
use photocraft_engine::scene::spatial::TILE_PHYSICAL;
use photocraft_engine::world_brush::{
    DAB_FLAG_DUAL, DAB_FLAG_SAMPLED, GpuAssetKey, GpuAssetPayload, GpuDabRecord, GpuTileBrushStroke, MAX_GPU_DABS_PER_TILE_CONSERVATIVE,
    MAX_GPU_DABS_PER_TILE_DESKTOP, tile_dither_world_origin_u32x4,
};
#[cfg(not(target_arch = "wasm32"))]
use photocraft_engine::world_tiles::CHECKPOINT_RGBA16_LEN;
use photocraft_engine::world_tiles::{GpuCheckpointTarget, GpuTileBakeJob, GpuTileItem, LayerTileKey, WorldTileManager};

use super::Result;
#[cfg(not(target_arch = "wasm32"))]
use super::atlas::LayerTileSlotKey;
use super::atlas::{PageLayout, PerLayerTileAtlas, SlotOrigin, copy_aligned_buffer_to_atlas_slot};
use super::brush_assets::GpuBrushAssetPool;
use super::brush_shader::{
    ALIGNED_TILE_RGBA8_U32S, CAPSULE_FLAG_ERASE, CAPSULE_FLAG_PRESERVE_ALPHA, CLEAR_MODE_UNPACK_RGBA16, CLEAR_MODE_ZERO, GPU_NONE_INDEX, GpuBrushPipelines,
    GpuCapsuleParams, GpuClearUnpackParams, GpuDab, GpuRectItemParams, GpuStrokeParams, GpuTilePackParams, GpuTileScratchPool, RECT_FLAG_BILINEAR_SRC,
    RECT_FLAG_PREMUL_SRC, RECT_FLAG_PRESERVE_ALPHA, RECT_KIND_BLEND, RECT_KIND_FILL, RECT_KIND_RGBA_OVER, SCRATCH_SLOTS_CONSERVATIVE, SCRATCH_SLOTS_DESKTOP,
    TILE_RGBA16_U32S, pack_flags_lod_layer,
};
use super::geometry::ALIGNED_ROW_BYTES;

/// Maximum static tiles baked on GPU in one interactive frame (desktop / conservative).
pub(crate) const MAX_GPU_BAKE_TILES_DESKTOP: usize = SCRATCH_SLOTS_DESKTOP as usize;
pub(crate) const MAX_GPU_BAKE_TILES_CONSERVATIVE: usize = SCRATCH_SLOTS_CONSERVATIVE as usize;

/// Soft dab budget per interactive frame across multiple tiles (the first tile of a frame
/// is always allowed up to `max_dabs_per_tile` so dense single tiles do not drop to CPU).
pub(crate) const MAX_GPU_DABS_PER_FRAME_DESKTOP: usize = 32_768;
pub(crate) const MAX_GPU_DABS_PER_FRAME_CONSERVATIVE: usize = 8_192;

const ALIGNED_TILE_RGBA8_BYTES: u64 = (ALIGNED_TILE_RGBA8_U32S as u64) * 4;
#[cfg(not(target_arch = "wasm32"))]
const RGBA8_READBACK_BUF_BYTES: u64 = ALIGNED_TILE_RGBA8_BYTES + 4;
#[cfg(not(target_arch = "wasm32"))]
const RGBA16_READBACK_BUF_BYTES: u64 = (TILE_RGBA16_U32S as u64) * 4;

#[cfg(not(target_arch = "wasm32"))]
const RGBA8_READBACK_SLOTS_DESKTOP: usize = (SCRATCH_SLOTS_DESKTOP as usize) * 4;
#[cfg(not(target_arch = "wasm32"))]
const RGBA8_READBACK_SLOTS_CONSERVATIVE: usize = (SCRATCH_SLOTS_CONSERVATIVE as usize) * 4;
#[cfg(not(target_arch = "wasm32"))]
const RGBA16_READBACK_SLOTS_DESKTOP: usize = 12;
#[cfg(not(target_arch = "wasm32"))]
const RGBA16_READBACK_SLOTS_CONSERVATIVE: usize = 6;

#[cfg(not(target_arch = "wasm32"))]
const RB_IDLE: u8 = 0;
#[cfg(not(target_arch = "wasm32"))]
const RB_PENDING_SUBMIT: u8 = 1;
#[cfg(not(target_arch = "wasm32"))]
const RB_MAPPING: u8 = 2;
#[cfg(not(target_arch = "wasm32"))]
const RB_READY: u8 = 3;
#[cfg(not(target_arch = "wasm32"))]
const RB_FAILED: u8 = 4;

// ---------------------------------------------------------------------------
// Shared L5 -> L6 Asset, Dab, and Stroke Conversion Helpers
// ---------------------------------------------------------------------------

/// Ensure an optional L5 [`GpuAssetPayload`] is resident in `pool`.
/// Returns `Some(None)` when `asset` is `None`, `Some(Some((key, base_meta)))` when resident,
/// or `None` when the asset pool cannot fit the payload without evicting current-batch assets.
pub(crate) fn ensure_gpu_asset(
    pool: &mut GpuBrushAssetPool,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    asset: Option<&(GpuAssetKey, GpuAssetPayload)>,
) -> Option<Option<(GpuAssetKey, u32)>> {
    let Some((key, payload)) = asset else {
        return Some(None);
    };
    let meta_base = match payload {
        GpuAssetPayload::TipMips(mips) => pool.ensure_tip_mips(device, queue, key.0, mips)?,
        GpuAssetPayload::Pattern(pat) => pool.ensure_pattern(device, queue, key.0, pat)?,
    };
    Some(Some((*key, meta_base)))
}

/// Convert one L5 [`GpuDabRecord`] into a WGSL [`GpuDab`], resolving its `tip_meta_idx`
/// from `pool` when `DAB_FLAG_SAMPLED` is set. Returns `None` if a sampled dab references a
/// missing/out-of-range mip descriptor.
pub(crate) fn convert_dab_record(
    rec: &GpuDabRecord,
    pool: &GpuBrushAssetPool,
    tip_key: Option<GpuAssetKey>,
    dual_tip_key: Option<GpuAssetKey>,
) -> Option<GpuDab> {
    let tip_meta_idx = if (rec.flags & DAB_FLAG_SAMPLED) != 0 {
        let key = if (rec.flags & DAB_FLAG_DUAL) != 0 { dual_tip_key? } else { tip_key? };
        pool.mip_meta_index(key.0, rec.mip_level)?
    } else {
        GPU_NONE_INDEX
    };
    Some(GpuDab {
        x0_x1: rec.x0_x1,
        y0_y1: rec.y0_y1,
        flags: rec.flags,
        tip_meta_idx,
        u0: rec.u0,
        v0: rec.v0,
        du_dx: rec.du_dx,
        dv_dx: rec.dv_dx,
        du_dy: rec.du_dy,
        dv_dy: rec.dv_dy,
        alpha: rec.alpha,
        opacity: rec.opacity,
        p0: rec.p0,
        p1: rec.p1,
        p2: rec.p2,
        p3: rec.p3,
        color: rec.color,
        depth_param: rec.depth_param,
        inv_rm: rec.inv_rm,
        aux0: rec.aux0,
        aux1: rec.aux1,
    })
}

/// Convert one L5 [`GpuTileBrushStroke`] into a WGSL [`GpuStrokeParams`].
#[inline]
pub(crate) fn convert_stroke_params(
    stroke: &GpuTileBrushStroke,
    tile_slot: u32,
    dab_start: u32,
    dab_count: u32,
    tex_meta_idx: u32,
    extra_flags: u32,
) -> GpuStrokeParams {
    GpuStrokeParams {
        tile_slot,
        dab_start,
        dab_count,
        flags: stroke.flags | extra_flags,
        blend_mode: stroke.blend_mode,
        dual_mode: stroke.dual_mode,
        tex_mode: stroke.tex_mode,
        tex_meta_idx,
        color: stroke.color,
        opacity: stroke.opacity,
        tex_depth: stroke.tex_depth,
        dbx: stroke.dbx,
        dby: stroke.dby,
        tex_origin_x: stroke.tex_origin_x,
        tex_origin_y: stroke.tex_origin_y,
        tex_step_x: stroke.tex_step_x,
        tex_step_y: stroke.tex_step_y,
        hx0: stroke.hx0,
        hy0: stroke.hy0,
        fx0: stroke.fx0,
        fy0: stroke.fy0,
        seed_lo: stroke.seed_lo,
        seed_hi: stroke.seed_hi,
        tile_bx0: stroke.tile_bx0,
        tile_by0: stroke.tile_by0,
    }
}

/// Resolve all tip/dual-tip/texture assets of `stroke` inside `pool` and pack its `dabs`
/// into `out_dabs`. Returns `(stroke_params, packed_dab_count)` or `None` if an asset failed to fit.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_stroke_into(
    stroke: &GpuTileBrushStroke,
    dabs_src: &[GpuDabRecord],
    tile_slot: u32,
    extra_flags: u32,
    pool: &mut GpuBrushAssetPool,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    out_dabs: &mut Vec<GpuDab>,
) -> Option<GpuStrokeParams> {
    let tip_key = ensure_gpu_asset(pool, device, queue, stroke.tip_asset.as_ref())?.map(|(k, _)| k);
    let dual_tip_key = ensure_gpu_asset(pool, device, queue, stroke.dual_tip_asset.as_ref())?.map(|(k, _)| k);
    let tex_meta_idx = ensure_gpu_asset(pool, device, queue, stroke.tex_asset.as_ref())?.map_or(GPU_NONE_INDEX, |(_, meta)| meta);

    let dab_start = u32::try_from(out_dabs.len()).ok()?;
    let mut converted = Vec::with_capacity(dabs_src.len());
    for rec in dabs_src {
        converted.push(convert_dab_record(rec, pool, tip_key, dual_tip_key)?);
    }
    let dab_count = u32::try_from(converted.len()).ok()?;
    out_dabs.extend(converted);
    Some(convert_stroke_params(stroke, tile_slot, dab_start, dab_count, tex_meta_idx, extra_flags))
}

// ---------------------------------------------------------------------------
// Chronological Prepared Bake Plan
// ---------------------------------------------------------------------------

enum PreparedBakeStep {
    Strokes { strokes: Vec<GpuStrokeParams>, dabs: Vec<GpuDab> },
    Capsules { capsules: Vec<GpuCapsuleParams>, pts: Vec<[f32; 2]> },
    Rects { items: Vec<GpuRectItemParams>, payload: Vec<u8> },
    Checkpoint(GpuCheckpointTarget),
}

struct PreparedStaticTileBake {
    tile_slot: u32,
    atlas_slot: u32,
    key: LayerTileKey,
    scope_gen: u64,
    validated_seq: u64,
    aliased: bool,
    total_rendered_objects: usize,
    base_checkpoint_rgba16: Option<Arc<Vec<u16>>>,
    steps: Vec<PreparedBakeStep>,
}

// ---------------------------------------------------------------------------
// Non-Blocking Async `MAP_READ` Readback Ring (Native + WASM Stub)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
struct Rgba8ReadbackMeta {
    key: LayerTileKey,
    scope_gen: u64,
    validated_seq: u64,
    rendered_objects: usize,
}

#[cfg(not(target_arch = "wasm32"))]
struct Rgba8ReadbackSlot {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    meta: Option<Rgba8ReadbackMeta>,
}

#[cfg(not(target_arch = "wasm32"))]
struct Rgba16ReadbackMeta {
    key: LayerTileKey,
    scope_gen: u64,
    target: GpuCheckpointTarget,
}

#[cfg(not(target_arch = "wasm32"))]
struct Rgba16ReadbackSlot {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    meta: Option<Rgba16ReadbackMeta>,
}

#[cfg(not(target_arch = "wasm32"))]
struct GpuReadbackRing {
    rgba8_slots: Vec<Rgba8ReadbackSlot>,
    rgba16_slots: Vec<Rgba16ReadbackSlot>,
}

#[cfg(not(target_arch = "wasm32"))]
impl GpuReadbackRing {
    fn new(device: &wgpu::Device, conservative: bool) -> Self {
        let n8 = if conservative { RGBA8_READBACK_SLOTS_CONSERVATIVE } else { RGBA8_READBACK_SLOTS_DESKTOP };
        let n16 = if conservative { RGBA16_READBACK_SLOTS_CONSERVATIVE } else { RGBA16_READBACK_SLOTS_DESKTOP };

        let mut rgba8_slots = Vec::with_capacity(n8);
        for _ in 0..n8 {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("world brush async rgba8 readback"),
                size: RGBA8_READBACK_BUF_BYTES,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            rgba8_slots.push(Rgba8ReadbackSlot { buffer, state: Arc::new(AtomicU8::new(RB_IDLE)), meta: None });
        }

        let mut rgba16_slots = Vec::with_capacity(n16);
        for _ in 0..n16 {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("world brush async rgba16 checkpoint readback"),
                size: RGBA16_READBACK_BUF_BYTES,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            rgba16_slots.push(Rgba16ReadbackSlot { buffer, state: Arc::new(AtomicU8::new(RB_IDLE)), meta: None });
        }

        Self { rgba8_slots, rgba16_slots }
    }

    fn vram_bytes(&self) -> u64 {
        let b8: u64 = self.rgba8_slots.iter().map(|s| s.buffer.size()).sum();
        let b16: u64 = self.rgba16_slots.iter().map(|s| s.buffer.size()).sum();
        b8.saturating_add(b16)
    }

    fn claim_rgba8(&mut self, meta: Rgba8ReadbackMeta) -> Option<usize> {
        for (idx, slot) in self.rgba8_slots.iter_mut().enumerate() {
            if slot.state.load(Ordering::Acquire) == RB_IDLE {
                slot.state.store(RB_PENDING_SUBMIT, Ordering::Release);
                slot.meta = Some(meta);
                return Some(idx);
            }
        }
        None
    }

    fn claim_rgba16(&mut self, meta: Rgba16ReadbackMeta) -> Option<usize> {
        for (idx, slot) in self.rgba16_slots.iter_mut().enumerate() {
            if slot.state.load(Ordering::Acquire) == RB_IDLE {
                slot.state.store(RB_PENDING_SUBMIT, Ordering::Release);
                slot.meta = Some(meta);
                return Some(idx);
            }
        }
        None
    }

    fn abort_pending_unsubmitted(&mut self, mut mgr: Option<&mut WorldTileManager>) {
        for slot in &mut self.rgba8_slots {
            if slot.state.load(Ordering::Acquire) == RB_PENDING_SUBMIT {
                slot.state.store(RB_IDLE, Ordering::Release);
                if let Some(meta) = slot.meta.take()
                    && let Some(mgr) = mgr.as_deref_mut()
                {
                    mgr.cancel_gpu_tile_inflight(meta.key);
                }
            }
        }
        for slot in &mut self.rgba16_slots {
            if slot.state.load(Ordering::Acquire) == RB_PENDING_SUBMIT {
                slot.state.store(RB_IDLE, Ordering::Release);
                slot.meta = None;
            }
        }
    }

    fn arm_pending_after_submit(&mut self) {
        for slot in &mut self.rgba8_slots {
            if slot.state.load(Ordering::Acquire) == RB_PENDING_SUBMIT {
                slot.state.store(RB_MAPPING, Ordering::Release);
                let flag = Arc::clone(&slot.state);
                slot.buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
                    flag.store(if res.is_ok() { RB_READY } else { RB_FAILED }, Ordering::Release);
                });
            }
        }
        for slot in &mut self.rgba16_slots {
            if slot.state.load(Ordering::Acquire) == RB_PENDING_SUBMIT {
                slot.state.store(RB_MAPPING, Ordering::Release);
                let flag = Arc::clone(&slot.state);
                slot.buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
                    flag.store(if res.is_ok() { RB_READY } else { RB_FAILED }, Ordering::Release);
                });
            }
        }
    }

    fn has_any_mapping(&self) -> bool {
        self.rgba8_slots.iter().any(|s| s.state.load(Ordering::Acquire) == RB_MAPPING)
            || self.rgba16_slots.iter().any(|s| s.state.load(Ordering::Acquire) == RB_MAPPING)
    }

    fn has_pending_for_scope(&self, scope_gen: u64) -> bool {
        if scope_gen == 0 {
            return false;
        }
        let active_state = |st: u8| matches!(st, RB_PENDING_SUBMIT | RB_MAPPING | RB_READY);
        self.rgba8_slots.iter().any(|s| active_state(s.state.load(Ordering::Acquire)) && s.meta.as_ref().is_some_and(|m| m.scope_gen == scope_gen))
            || self.rgba16_slots.iter().any(|s| active_state(s.state.load(Ordering::Acquire)) && s.meta.as_ref().is_some_and(|m| m.scope_gen == scope_gen))
    }

    fn invalidate_scope(&mut self) {
        for slot in &mut self.rgba8_slots {
            if let Some(meta) = slot.meta.as_mut() {
                meta.scope_gen = 0;
            }
            if slot.state.load(Ordering::Acquire) == RB_PENDING_SUBMIT {
                slot.state.store(RB_IDLE, Ordering::Release);
                slot.meta = None;
            }
        }
        for slot in &mut self.rgba16_slots {
            if let Some(meta) = slot.meta.as_mut() {
                meta.scope_gen = 0;
            }
            if slot.state.load(Ordering::Acquire) == RB_PENDING_SUBMIT {
                slot.state.store(RB_IDLE, Ordering::Release);
                slot.meta = None;
            }
        }
    }

    fn poll_and_drain(
        &mut self,
        device: &wgpu::Device,
        mgr: &mut WorldTileManager,
        atlas: &mut PerLayerTileAtlas,
        current_scope_gen: u64,
        uploaded_static_for_mip: &mut Vec<(u8, photocraft_engine::scene::spatial::TileKey)>,
        wait_blocking: bool,
    ) -> (u64, u64) {
        if self.has_any_mapping() {
            let poll_type = if wait_blocking { wgpu::PollType::wait_indefinitely() } else { wgpu::PollType::Poll };
            let _ = device.poll(poll_type);
        }

        let mut rgba8_done = 0u64;
        let mut ckpt_done = 0u64;

        for slot in &mut self.rgba8_slots {
            let st = slot.state.load(Ordering::Acquire);
            if st == RB_READY {
                let meta = slot.meta.take();
                let mut decoded: Option<(bool, Vec<u8>)> = None;
                {
                    let slice = slot.buffer.slice(..);
                    if let Ok(view) = slice.get_mapped_range() {
                        let bytes: &[u8] = &view;
                        let flag_off = ALIGNED_TILE_RGBA8_BYTES as usize;
                        let nonempty = bytes.get(flag_off..flag_off + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map_or(1u32, u32::from_le_bytes) != 0;
                        if nonempty {
                            if let Some(tight) = strip_aligned_tile_rows(bytes) {
                                decoded = Some((true, tight));
                            }
                        } else {
                            decoded = Some((false, Vec::new()));
                        }
                    }
                }
                slot.buffer.unmap();
                slot.state.store(RB_IDLE, Ordering::Release);

                if let Some(meta) = meta {
                    if meta.scope_gen != 0 && meta.scope_gen == current_scope_gen {
                        if let Some((nonempty, tight)) = decoded {
                            let rgba8 = if nonempty {
                                Some(tight)
                            } else {
                                // Free transparent GpuStatic slot and mark sparse empty.
                                let skey = LayerTileSlotKey { layer_id: meta.key.layer, tile: meta.key.tile, dynamic: false };
                                if atlas.peek_slot(skey).is_some_and(|(_, m)| {
                                    m.scope_gen == meta.scope_gen && m.origin == SlotOrigin::GpuStatic && m.validated_seq <= meta.validated_seq
                                }) {
                                    atlas.mark_empty(meta.key.layer, meta.key.tile, meta.validated_seq);
                                    uploaded_static_for_mip.push((meta.key.layer, meta.key.tile));
                                }
                                None
                            };
                            if mgr.ingest_gpu_baked_tile(meta.key, meta.scope_gen, meta.validated_seq, rgba8, meta.rendered_objects) {
                                rgba8_done = rgba8_done.saturating_add(1);
                            }
                        } else {
                            mgr.cancel_gpu_tile_inflight(meta.key);
                        }
                    } else {
                        mgr.cancel_gpu_tile_inflight(meta.key);
                    }
                }
            } else if st == RB_FAILED {
                if let Some(meta) = slot.meta.take() {
                    mgr.cancel_gpu_tile_inflight(meta.key);
                }
                slot.state.store(RB_IDLE, Ordering::Release);
            }
        }

        for slot in &mut self.rgba16_slots {
            let st = slot.state.load(Ordering::Acquire);
            if st == RB_READY {
                let meta = slot.meta.take();
                let mut rgba16: Option<Vec<u16>> = None;
                {
                    let slice = slot.buffer.slice(..);
                    if let Ok(view) = slice.get_mapped_range() {
                        let bytes: &[u8] = &view;
                        if bytes.len() >= RGBA16_READBACK_BUF_BYTES as usize {
                            let mut out = Vec::with_capacity(CHECKPOINT_RGBA16_LEN);
                            for &[lo, hi] in bytes.get(..RGBA16_READBACK_BUF_BYTES as usize).unwrap_or_default().as_chunks::<2>().0 {
                                out.push(u16::from_le_bytes([lo, hi]));
                            }
                            if out.len() == CHECKPOINT_RGBA16_LEN {
                                rgba16 = Some(out);
                            }
                        }
                    }
                }
                slot.buffer.unmap();
                slot.state.store(RB_IDLE, Ordering::Release);

                if let (Some(meta), Some(data)) = (meta, rgba16)
                    && meta.scope_gen != 0
                    && meta.scope_gen == current_scope_gen
                    && mgr.ingest_gpu_checkpoint(meta.scope_gen, meta.key, &meta.target, data)
                {
                    ckpt_done = ckpt_done.saturating_add(1);
                }
            } else if st == RB_FAILED {
                slot.meta = None;
                slot.state.store(RB_IDLE, Ordering::Release);
            }
        }

        (rgba8_done, ckpt_done)
    }
}

#[cfg(target_arch = "wasm32")]
struct GpuReadbackRing;

#[cfg(target_arch = "wasm32")]
impl GpuReadbackRing {
    fn new(_device: &wgpu::Device, _conservative: bool) -> Self {
        Self
    }

    fn vram_bytes(&self) -> u64 {
        0
    }

    fn abort_pending_unsubmitted(&mut self, _mgr: Option<&mut WorldTileManager>) {}

    fn arm_pending_after_submit(&mut self) {}

    fn has_pending_for_scope(&self, _scope_gen: u64) -> bool {
        false
    }

    fn invalidate_scope(&mut self) {}

    fn poll_and_drain(
        &mut self,
        _device: &wgpu::Device,
        _mgr: &mut WorldTileManager,
        _atlas: &mut PerLayerTileAtlas,
        _current_scope_gen: u64,
        _uploaded_static_for_mip: &mut Vec<(u8, photocraft_engine::scene::spatial::TileKey)>,
        _wait_blocking: bool,
    ) -> (u64, u64) {
        (0, 0)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn strip_aligned_tile_rows(aligned: &[u8]) -> Option<Vec<u8>> {
    let side = TILE_PHYSICAL as usize;
    let tight_row = side.checked_mul(4)?;
    let aligned_row = ALIGNED_ROW_BYTES as usize;
    let needed = aligned_row.checked_mul(side)?;
    if aligned.len() < needed {
        return None;
    }
    let mut out = Vec::with_capacity(tight_row.checked_mul(side)?);
    for y in 0..side {
        let off = y.saturating_mul(aligned_row);
        out.extend_from_slice(aligned.get(off..off + tight_row)?);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// `GpuTileBaker`
// ---------------------------------------------------------------------------

/// Per-frame budgeted GPU static tile baker (`TRL-09-B`) with lazy scratch & async readback pools.
pub(crate) struct GpuTileBaker {
    conservative: bool,
    scratch: Option<GpuTileScratchPool>,
    readbacks: Option<GpuReadbackRing>,
    queued: Vec<PreparedStaticTileBake>,
    queued_dabs: usize,
    throttled_this_frame: bool,
    pub(crate) baked_tiles_total: u64,
    pub(crate) baked_dabs_total: u64,
    pub(crate) fallback_cpu_tiles_total: u64,
    pub(crate) readback_completed_total: u64,
    pub(crate) checkpoints_ingested_total: u64,
}

impl GpuTileBaker {
    pub(crate) fn new(conservative: bool) -> Self {
        Self {
            conservative,
            scratch: None,
            readbacks: None,
            queued: Vec::new(),
            queued_dabs: 0,
            throttled_this_frame: false,
            baked_tiles_total: 0,
            baked_dabs_total: 0,
            fallback_cpu_tiles_total: 0,
            readback_completed_total: 0,
            checkpoints_ingested_total: 0,
        }
    }

    pub(crate) fn begin_frame(&mut self) {
        self.queued.clear();
        self.queued_dabs = 0;
        self.throttled_this_frame = false;
    }

    #[inline]
    pub(crate) fn max_tiles_per_frame(&self) -> usize {
        if self.conservative { MAX_GPU_BAKE_TILES_CONSERVATIVE } else { MAX_GPU_BAKE_TILES_DESKTOP }
    }

    #[inline]
    pub(crate) fn max_dabs_per_frame(&self) -> usize {
        if self.conservative { MAX_GPU_DABS_PER_FRAME_CONSERVATIVE } else { MAX_GPU_DABS_PER_FRAME_DESKTOP }
    }

    #[inline]
    pub(crate) fn max_dabs_per_tile(&self) -> usize {
        if self.conservative { MAX_GPU_DABS_PER_TILE_CONSERVATIVE } else { MAX_GPU_DABS_PER_TILE_DESKTOP }
    }

    /// True while this frame still has tile and dab budget available to accept another static tile.
    #[inline]
    pub(crate) fn can_accept_more(&self) -> bool {
        self.queued.len() < self.max_tiles_per_frame() && (self.queued.is_empty() || self.queued_dabs < self.max_dabs_per_frame())
    }

    pub(crate) fn mark_throttled(&mut self) {
        self.throttled_this_frame = true;
    }

    pub(crate) fn was_throttled_this_frame(&self) -> bool {
        self.throttled_this_frame
    }

    pub(crate) fn has_queued(&self) -> bool {
        !self.queued.is_empty()
    }

    pub(crate) fn record_fallback_cpu(&mut self) {
        self.fallback_cpu_tiles_total = self.fallback_cpu_tiles_total.saturating_add(1);
    }

    /// Ensure the shared `GpuTileScratchPool` is allocated (also reused by `GpuLiveBrushEngine`).
    pub(crate) fn ensure_scratch(&mut self, device: &wgpu::Device) -> &GpuTileScratchPool {
        let conservative = self.conservative;
        self.scratch.get_or_insert_with(|| {
            let tile_slots = if conservative { SCRATCH_SLOTS_CONSERVATIVE } else { SCRATCH_SLOTS_DESKTOP };
            let rgba16_slots = if conservative { 2 } else { 4 };
            GpuTileScratchPool::new_with_slots(device, tile_slots, rgba16_slots)
        })
    }

    /// Convert and enqueue one `GpuTileBakeJob` targeting `atlas_slot` (`SlotOrigin::GpuStatic`).
    /// Returns `Ok(true)` if enqueued, `Ok(false)` if an asset pool / budget limit requires CPU fallback.
    pub(crate) fn enqueue_job(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        asset_pool: &mut GpuBrushAssetPool,
        atlas_slot: u32,
        job: GpuTileBakeJob,
    ) -> Result<bool> {
        if self.queued.len() >= self.max_tiles_per_frame() {
            self.throttled_this_frame = true;
            return Ok(false);
        }
        let tile_slot = u32::try_from(self.queued.len()).map_err(|_| "GPU scratch tile slot overflow".to_owned())?;
        let mut steps: Vec<PreparedBakeStep> = Vec::new();
        let mut tile_dabs = 0usize;

        // Index checkpoint targets by `after_item_idx` (already sorted ascending by `extract_layer_tile_gpu_plan`).
        let mut ckpt_iter = job.checkpoint_targets.into_iter().peekable();

        for (item_idx, item) in job.items.into_iter().enumerate() {
            match item {
                GpuTileItem::BrushStroke(stroke) => {
                    let append_to_existing = matches!(steps.last(), Some(PreparedBakeStep::Strokes { .. }));
                    if !append_to_existing {
                        steps.push(PreparedBakeStep::Strokes { strokes: Vec::new(), dabs: Vec::new() });
                    }
                    let Some(PreparedBakeStep::Strokes { strokes, dabs }) = steps.last_mut() else {
                        return Ok(false);
                    };
                    let dabs_before = dabs.len();
                    let Some(params) = prepare_stroke_into(&stroke, &stroke.dabs, tile_slot, 0, asset_pool, device, queue, dabs) else {
                        return Ok(false);
                    };
                    tile_dabs = tile_dabs.saturating_add(dabs.len().saturating_sub(dabs_before));
                    strokes.push(params);
                }
                GpuTileItem::LegacyCapsule { pts, outer, sub_scale, color, erase, preserve_alpha } => {
                    let append_to_existing = matches!(steps.last(), Some(PreparedBakeStep::Capsules { .. }));
                    if !append_to_existing {
                        steps.push(PreparedBakeStep::Capsules { capsules: Vec::new(), pts: Vec::new() });
                    }
                    let Some(PreparedBakeStep::Capsules { capsules, pts: out_pts }) = steps.last_mut() else {
                        return Ok(false);
                    };
                    let Ok(pt_start) = u32::try_from(out_pts.len()) else {
                        return Ok(false);
                    };
                    let Ok(pt_count) = u32::try_from(pts.len()) else {
                        return Ok(false);
                    };
                    out_pts.extend(pts);
                    let mut flags = 0u32;
                    if erase {
                        flags |= CAPSULE_FLAG_ERASE;
                    }
                    if preserve_alpha {
                        flags |= CAPSULE_FLAG_PRESERVE_ALPHA;
                    }
                    capsules.push(GpuCapsuleParams { tile_slot, pt_start, pt_count, flags, outer, sub_scale, _pad0: 0, _pad1: 0, color });
                }
                GpuTileItem::RectPatchFill { start_x, start_y, size_x, size_y, bounds, color, preserve_alpha, mask } => {
                    let append_to_existing = matches!(steps.last(), Some(PreparedBakeStep::Rects { .. }));
                    if !append_to_existing {
                        steps.push(PreparedBakeStep::Rects { items: Vec::new(), payload: Vec::new() });
                    }
                    let Some(PreparedBakeStep::Rects { items, payload }) = steps.last_mut() else {
                        return Ok(false);
                    };
                    pad_vec_to_4(payload);
                    let Ok(mask_off) = u32::try_from(payload.len()) else {
                        return Ok(false);
                    };
                    payload.extend_from_slice(&mask.gray);
                    let flags = if preserve_alpha { RECT_FLAG_PRESERVE_ALPHA } else { 0 };
                    items.push(GpuRectItemParams {
                        tile_slot,
                        kind: RECT_KIND_FILL,
                        flags,
                        src_w: mask.width,
                        src_h: mask.height,
                        rgba_byte_offset: 0,
                        mask_byte_offset: mask_off,
                        _pad: 0,
                        start_x,
                        start_y,
                        size_x,
                        size_y,
                        bounds,
                        color,
                    });
                }
                GpuTileItem::RectPatchBlend { start_x, start_y, size_x, size_y, bounds, preserve_alpha, rgba, mask } => {
                    let append_to_existing = matches!(steps.last(), Some(PreparedBakeStep::Rects { .. }));
                    if !append_to_existing {
                        steps.push(PreparedBakeStep::Rects { items: Vec::new(), payload: Vec::new() });
                    }
                    let Some(PreparedBakeStep::Rects { items, payload }) = steps.last_mut() else {
                        return Ok(false);
                    };
                    pad_vec_to_4(payload);
                    let Ok(rgba_off) = u32::try_from(payload.len()) else {
                        return Ok(false);
                    };
                    payload.extend_from_slice(&rgba.rgba);
                    pad_vec_to_4(payload);
                    let Ok(mask_off) = u32::try_from(payload.len()) else {
                        return Ok(false);
                    };
                    payload.extend_from_slice(&mask.gray);
                    let flags = if preserve_alpha { RECT_FLAG_PRESERVE_ALPHA } else { 0 };
                    items.push(GpuRectItemParams {
                        tile_slot,
                        kind: RECT_KIND_BLEND,
                        flags,
                        src_w: rgba.width,
                        src_h: rgba.height,
                        rgba_byte_offset: rgba_off,
                        mask_byte_offset: mask_off,
                        _pad: 0,
                        start_x,
                        start_y,
                        size_x,
                        size_y,
                        bounds,
                        color: [0.0; 4],
                    });
                }
                GpuTileItem::RectRgbaOver { start_x, start_y, size_x, size_y, bounds, preserve_alpha, premul, nearest, rgba } => {
                    let append_to_existing = matches!(steps.last(), Some(PreparedBakeStep::Rects { .. }));
                    if !append_to_existing {
                        steps.push(PreparedBakeStep::Rects { items: Vec::new(), payload: Vec::new() });
                    }
                    let Some(PreparedBakeStep::Rects { items, payload }) = steps.last_mut() else {
                        return Ok(false);
                    };
                    pad_vec_to_4(payload);
                    let Ok(rgba_off) = u32::try_from(payload.len()) else {
                        return Ok(false);
                    };
                    payload.extend_from_slice(&rgba.rgba);
                    let mut flags = 0u32;
                    if preserve_alpha {
                        flags |= RECT_FLAG_PRESERVE_ALPHA;
                    }
                    if premul {
                        flags |= RECT_FLAG_PREMUL_SRC;
                    }
                    if !nearest {
                        flags |= RECT_FLAG_BILINEAR_SRC;
                    }
                    items.push(GpuRectItemParams {
                        tile_slot,
                        kind: RECT_KIND_RGBA_OVER,
                        flags,
                        src_w: rgba.width,
                        src_h: rgba.height,
                        rgba_byte_offset: rgba_off,
                        mask_byte_offset: 0,
                        _pad: 0,
                        start_x,
                        start_y,
                        size_x,
                        size_y,
                        bounds,
                        color: [0.0; 4],
                    });
                }
            }

            while ckpt_iter.peek().is_some_and(|t| t.after_item_idx == item_idx) {
                if let Some(target) = ckpt_iter.next() {
                    steps.push(PreparedBakeStep::Checkpoint(target));
                }
            }
        }

        self.queued.push(PreparedStaticTileBake {
            tile_slot,
            atlas_slot,
            key: job.key,
            scope_gen: job.scope_gen,
            validated_seq: job.validated_seq,
            aliased: job.aliased,
            total_rendered_objects: job.total_rendered_objects,
            base_checkpoint_rgba16: job.base_checkpoint_rgba16,
            steps,
        });
        self.queued_dabs = self.queued_dabs.saturating_add(tile_dabs);
        self.baked_tiles_total = self.baked_tiles_total.saturating_add(1);
        self.baked_dabs_total = self.baked_dabs_total.saturating_add(tile_dabs as u64);
        Ok(true)
    }

    /// Encode all queued static tile bakes into the frame's shared `CommandEncoder`:
    /// 1. `cs_clear_or_unpack_tile` (zeros or unpacks matched `TRL-CHK` `Rgba16Unorm` base)
    /// 2. Chronological brush strokes, legacy capsules, rect items, and intermediate `TRL-CHK` packs
    /// 3. Final `cs_pack_layer_tile` (`clear_nonempty_flags = true`)
    /// 4. Direct `copy_aligned_buffer_to_atlas_slot` into `atlas_texture` (`SlotOrigin::GpuStatic`)
    /// 5. Best-effort non-blocking async `MAP_READ` readback copies (native only)
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_queued_into(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipelines: &GpuBrushPipelines,
        asset_pool: &GpuBrushAssetPool,
        atlas_layout: PageLayout,
        atlas_texture: &wgpu::Texture,
        mgr: &mut WorldTileManager,
    ) -> Result<()> {
        if self.queued.is_empty() {
            return Ok(());
        }
        let queued = std::mem::take(&mut self.queued);
        let conservative = self.conservative;
        let scratch = self.scratch.get_or_insert_with(|| {
            let tile_slots = if conservative { SCRATCH_SLOTS_CONSERVATIVE } else { SCRATCH_SLOTS_DESKTOP };
            let rgba16_slots = if conservative { 2 } else { 4 };
            GpuTileScratchPool::new_with_slots(device, tile_slots, rgba16_slots)
        });
        let readbacks = self.readbacks.get_or_insert_with(|| GpuReadbackRing::new(device, conservative));

        // 1. Batched init pass: zero cold tiles or unpack matched TRL-CHK Rgba16Unorm bases.
        let mut clear_params: Vec<GpuClearUnpackParams> = Vec::with_capacity(queued.len());
        let mut src_rgba16_bytes: Vec<u8> = Vec::new();
        for tile in &queued {
            if let Some(rgba16) = tile.base_checkpoint_rgba16.as_deref() {
                let u32_off = u32::try_from(src_rgba16_bytes.len() / 4).map_err(|_| "TRL-CHK base offset overflow".to_owned())?;
                src_rgba16_bytes.reserve(rgba16.len().saturating_mul(2));
                for &v in rgba16 {
                    src_rgba16_bytes.extend_from_slice(&v.to_le_bytes());
                }
                clear_params.push(GpuClearUnpackParams { tile_slot: tile.tile_slot, mode: CLEAR_MODE_UNPACK_RGBA16, src_u32_offset: u32_off, _pad: 0 });
            } else {
                clear_params.push(GpuClearUnpackParams { tile_slot: tile.tile_slot, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 });
            }
        }
        let src_rgba16_upload =
            if src_rgba16_bytes.is_empty() { None } else { Some(upload_init_storage_buffer(device, "world brush base rgba16 unpack", &src_rgba16_bytes)?) };
        let src_rgba16_ref = src_rgba16_upload.as_ref().unwrap_or(&scratch.dummy_storage);
        pipelines.encode_clear_or_unpack_tiles(device, encoder, &scratch.layer_scratch, src_rgba16_ref, &clear_params)?;

        // 2. Execute each tile's chronological items & optional intermediate TRL-CHK snapshots.
        for tile in &queued {
            for step in &tile.steps {
                match step {
                    PreparedBakeStep::Strokes { strokes, dabs } => {
                        pipelines.encode_raster_strokes(device, encoder, asset_pool, scratch, strokes, dabs)?;
                    }
                    PreparedBakeStep::Capsules { capsules, pts } => {
                        pipelines.encode_raster_legacy_capsules(device, encoder, scratch, capsules, pts)?;
                    }
                    PreparedBakeStep::Rects { items, payload } => {
                        pipelines.encode_composite_rect_items(device, encoder, scratch, items, payload)?;
                    }
                    PreparedBakeStep::Checkpoint(target) => {
                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            if let Some(rb_idx) = readbacks.claim_rgba16(Rgba16ReadbackMeta { key: tile.key, scope_gen: tile.scope_gen, target: *target }) {
                                let (base_wx, base_wy) = tile_dither_world_origin_u32x4(tile.key.tile);
                                let pack = GpuTilePackParams {
                                    tile_slot: tile.tile_slot,
                                    out_rgba8_slot: GPU_NONE_INDEX,
                                    out_rgba16_slot: 0,
                                    flags_lod_layer: pack_flags_lod_layer(tile.aliased, tile.key.tile.lod, tile.key.layer),
                                    base_wx,
                                    base_wy,
                                    nonempty_flag_idx: GPU_NONE_INDEX,
                                    _pad: [0; 3],
                                };
                                pipelines.encode_pack_layer_tiles(device, encoder, scratch, &[pack], false)?;
                                if let Some(rb_slot) = readbacks.rgba16_slots.get(rb_idx) {
                                    encoder.copy_buffer_to_buffer(&scratch.packed_rgba16, 0, &rb_slot.buffer, 0, RGBA16_READBACK_BUF_BYTES);
                                }
                            }
                        }
                        #[cfg(target_arch = "wasm32")]
                        let _ = target;
                    }
                }
            }
        }

        // 3. Final batched pack pass (`Rgba8Unorm` + `nonempty_flags`).
        let mut final_packs: Vec<GpuTilePackParams> = Vec::with_capacity(queued.len());
        for tile in &queued {
            let (base_wx, base_wy) = tile_dither_world_origin_u32x4(tile.key.tile);
            final_packs.push(GpuTilePackParams {
                tile_slot: tile.tile_slot,
                out_rgba8_slot: tile.tile_slot,
                out_rgba16_slot: GPU_NONE_INDEX,
                flags_lod_layer: pack_flags_lod_layer(tile.aliased, tile.key.tile.lod, tile.key.layer),
                base_wx,
                base_wy,
                nonempty_flag_idx: tile.tile_slot,
                _pad: [0; 3],
            });
        }
        pipelines.encode_pack_layer_tiles(device, encoder, scratch, &final_packs, true)?;

        // 4. Direct GPU copy into `PerLayerTileAtlas` + best-effort non-blocking async readback copy.
        for tile in &queued {
            let src_off = scratch.rgba8_slot_byte_offset(tile.tile_slot);
            copy_aligned_buffer_to_atlas_slot(encoder, &scratch.packed_rgba8, src_off, atlas_texture, atlas_layout.slot_address(tile.atlas_slot));

            #[cfg(not(target_arch = "wasm32"))]
            if let Some(rb_idx) = readbacks.claim_rgba8(Rgba8ReadbackMeta {
                key: tile.key,
                scope_gen: tile.scope_gen,
                validated_seq: tile.validated_seq,
                rendered_objects: tile.total_rendered_objects,
            }) && let Some(rb_slot) = readbacks.rgba8_slots.get(rb_idx)
            {
                encoder.copy_buffer_to_buffer(&scratch.packed_rgba8, src_off, &rb_slot.buffer, 0, ALIGNED_TILE_RGBA8_BYTES);
                let flag_off = u64::from(tile.tile_slot).saturating_mul(4);
                encoder.copy_buffer_to_buffer(&scratch.nonempty_flags, flag_off, &rb_slot.buffer, ALIGNED_TILE_RGBA8_BYTES, 4);
                mgr.mark_gpu_tile_inflight(tile.key, tile.scope_gen, tile.validated_seq);
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (readbacks, mgr);

        Ok(())
    }

    /// Release any readback slots claimed in `RB_PENDING_SUBMIT` when encoding failed before
    /// `queue.submit()`, cancelling their `WorldTileManager::gpu_inflight` marks so no tile wedges.
    pub(crate) fn abort_unsubmitted_readbacks(&mut self, mgr: Option<&mut WorldTileManager>) {
        if let Some(readbacks) = self.readbacks.as_mut() {
            readbacks.abort_pending_unsubmitted(mgr);
        }
    }

    /// Arm `map_async(Read)` on all readback slots copied in the just-submitted `CommandEncoder`.
    pub(crate) fn arm_submitted_readbacks(&mut self) {
        if let Some(readbacks) = self.readbacks.as_mut() {
            readbacks.arm_pending_after_submit();
        }
    }

    /// Non-blocking poll (never `PollType::Wait`) of async readbacks at frame start.
    /// Ingests completed `Rgba8Unorm` tiles and `Rgba16Unorm` checkpoints into `mgr`.
    pub(crate) fn poll_readbacks(
        &mut self,
        device: &wgpu::Device,
        mgr: &mut WorldTileManager,
        atlas: &mut PerLayerTileAtlas,
        current_scope_gen: u64,
        uploaded_static_for_mip: &mut Vec<(u8, photocraft_engine::scene::spatial::TileKey)>,
    ) -> (u64, u64) {
        let Some(readbacks) = self.readbacks.as_mut() else {
            return (0, 0);
        };
        readbacks.abort_pending_unsubmitted(Some(mgr));
        let (done8, done16) = readbacks.poll_and_drain(device, mgr, atlas, current_scope_gen, uploaded_static_for_mip, false);
        self.readback_completed_total = self.readback_completed_total.saturating_add(done8);
        self.checkpoints_ingested_total = self.checkpoints_ingested_total.saturating_add(done16);
        (done8, done16)
    }

    #[cfg(test)]
    pub(crate) fn drain_readbacks_blocking(
        &mut self,
        device: &wgpu::Device,
        mgr: &mut WorldTileManager,
        atlas: &mut PerLayerTileAtlas,
        current_scope_gen: u64,
    ) -> (u64, u64) {
        let Some(readbacks) = self.readbacks.as_mut() else {
            return (0, 0);
        };
        let mut dummy_mips = Vec::new();
        let (done8, done16) = readbacks.poll_and_drain(device, mgr, atlas, current_scope_gen, &mut dummy_mips, true);
        self.readback_completed_total = self.readback_completed_total.saturating_add(done8);
        self.checkpoints_ingested_total = self.checkpoints_ingested_total.saturating_add(done16);
        (done8, done16)
    }

    pub(crate) fn has_pending_readbacks(&self, scope_gen: u64) -> bool {
        self.readbacks.as_ref().is_some_and(|r| r.has_pending_for_scope(scope_gen))
    }

    pub(crate) fn reset_scope(&mut self) {
        self.queued.clear();
        self.queued_dabs = 0;
        self.throttled_this_frame = false;
        if let Some(readbacks) = self.readbacks.as_mut() {
            readbacks.invalidate_scope();
        }
    }

    /// Release all lazily allocated scratch and readback buffers (e.g. on `purge_slots` / `Fault::Lost`).
    pub(crate) fn purge_pools(&mut self) {
        self.queued.clear();
        self.queued_dabs = 0;
        self.throttled_this_frame = false;
        self.scratch = None;
        self.readbacks = None;
    }

    pub(crate) fn vram_bytes(&self) -> u64 {
        let s = self.scratch.as_ref().map_or(0, GpuTileScratchPool::vram_bytes);
        let r = self.readbacks.as_ref().map_or(0, GpuReadbackRing::vram_bytes);
        s.saturating_add(r)
    }
}

fn pad_vec_to_4(buf: &mut Vec<u8>) {
    let rem = buf.len() % 4;
    if rem != 0 {
        buf.resize(buf.len().saturating_add(4 - rem), 0);
    }
}

fn upload_init_storage_buffer(device: &wgpu::Device, label: &str, data: &[u8]) -> Result<wgpu::Buffer> {
    let aligned_len = (data.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT).max(16);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: aligned_len,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: true,
    });
    let copied = match buffer.slice(..).get_mapped_range_mut() {
        Ok(mut view) if view.len() >= data.len() => {
            if !data.is_empty() {
                view.slice(..data.len()).copy_from_slice(data);
            }
            Ok(())
        }
        _ => Err(format!("Failed to map GPU init buffer {label}")),
    };
    buffer.unmap();
    copied?;
    Ok(buffer)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::komaphone_world_gpu::atlas::{AllocOutcome, AtlasConfig, LayerSlotKind, SlotAllocRequest, initialize_tile_atlas_texture};
    use crate::komaphone_world_gpu::brush_shader::GpuBrushCapabilities;
    use photocraft_engine::{
        paint::{BrushSettings, presets},
        scene::{
            CanvasId, OwnerId, RegionKey, Srgba, Stroke, StrokeId,
            brush::BrushBlendMode,
            shared::{AcceptedOp, DeviceId, Edit, OpId, WorldOp, WorldState},
            spatial::TileKey,
        },
        world_brush::to_stroke_brush,
        world_tiles::{LayerTileComposeParams, LayerTileGpuPlan, ScopeKey, TileBudget, WorldSceneIndex, compose_world_layer_tile},
    };

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }

    #[test]
    fn gpu_tile_baker_end_to_end_parity_and_async_readback_ingest() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let caps = GpuBrushCapabilities::detect(&rs.device, &rs.adapter.get_info());
        if !caps.supported {
            return;
        }
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);
        let cid = CanvasId::new(&hex(0xBA01)).unwrap();
        let author = OwnerId::new(&hex(0xBA02)).unwrap();
        let dev = DeviceId::new(&hex(0xBA03)).unwrap();
        let mut world = WorldState::new(cid, author, "GpuTileBaker Test".into()).unwrap();

        // Add multi-bristle Filbert Paint + Canvas Texture + Rake strokes across tile (94, 0, 0).
        for (idx, (preset, color, size)) in [
            ("Filbert Paint", [0.82, 0.24, 0.18, 0.85], 42.0_f32),
            ("Canvas Texture", [0.18, 0.52, 0.78, 0.75], 54.0_f32),
            ("Rake", [0.14, 0.68, 0.34, 0.90], 36.0_f32),
        ]
        .into_iter()
        .enumerate()
        {
            let mut b: BrushSettings = presets::builtin().into_iter().find(|p| p.name == preset).unwrap().brush;
            b.size = size;
            b.color = color;
            b.opacity = color[3];
            b.smoothing.enabled = false;
            b.seed = (idx as u64 + 1) * 77;
            let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
            sb.mode = BrushBlendMode::Normal;
            let stroke = Stroke {
                id: StrokeId::new(&hex(0xBA10 + idx as u128)).unwrap(),
                canvas: cid,
                owner: author,
                revision: 0,
                anchor: RegionKey::default(),
                points: vec![[30.0 + idx as f64 * 12.0, 40.0], [210.0, 190.0 - idx as f64 * 15.0]],
                width: f64::from(size),
                color: Srgba { rgba: color },
                erase: false,
                preserve_alpha: false,
                brush: Some(Box::new(sb)),
                samples: None,
                layer: 0,
            };
            let rev = world.revision + 1;
            let seq = world.next_sequence(dev).unwrap();
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&hex(0xBA20 + idx as u128)).unwrap(),
                        canvas: cid,
                        author,
                        device: dev,
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke },
                    },
                })
                .unwrap();
        }

        let idx = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let mut mgr = WorldTileManager::new(TileBudget::desktop(), None);
        mgr.set_scope(ScopeKey::new(1, "https://baker-test.invalid", author.as_str(), dev.as_str(), cid, None), Arc::clone(&idx));
        let sg = mgr.scope_gen();

        let tile = TileKey::new(94, 0, 0).unwrap();
        let lkey = LayerTileKey::new(tile, 0);
        let LayerTileGpuPlan::Ready(job) = mgr.extract_layer_tile_gpu_plan(lkey, 0, false, MAX_GPU_DABS_PER_TILE_DESKTOP, &mut |_| Ok(None)).unwrap() else {
            panic!("expected GPU plan Ready");
        };

        let atlas_cfg = AtlasConfig::desktop(8192, 256);
        let mut atlas = PerLayerTileAtlas::new(atlas_cfg, sg);
        let (atlas_tex, _atlas_view) = initialize_tile_atlas_texture(&rs.device, &rs.queue, atlas_cfg.layout, atlas_cfg.initial_pages, "baker test atlas");
        let AllocOutcome::Ready(slot) = atlas.allocate(
            SlotAllocRequest {
                key: LayerTileSlotKey { layer_id: 0, tile, dynamic: false },
                kind: LayerSlotKind::Static,
                origin: SlotOrigin::GpuStatic,
                validated_seq: job.validated_seq,
                scope_gen: sg,
                frame: 1,
                hidden_layers_mask: 0,
            },
            false,
        ) else {
            panic!("expected slot allocation");
        };

        let pipelines = GpuBrushPipelines::new(&rs.device);
        let mut assets = GpuBrushAssetPool::new(&rs.device, false);
        let mut baker = GpuTileBaker::new(false);
        baker.begin_frame();
        assets.begin_batch();
        assert!(baker.enqueue_job(&rs.device, &rs.queue, &mut assets, slot, job).unwrap());
        assert_eq!(baker.baked_tiles_total, 1);

        let mut encoder = rs.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("baker test enc") });
        baker.encode_queued_into(&rs.device, &mut encoder, &pipelines, &assets, atlas_cfg.layout, &atlas_tex, &mut mgr).unwrap();
        rs.queue.submit([encoder.finish()]);
        baker.arm_submitted_readbacks();
        assert!(baker.has_pending_readbacks(sg));
        assert!(mgr.is_gpu_tile_inflight(lkey));

        let (done8, _) = baker.drain_readbacks_blocking(&rs.device, &mut mgr, &mut atlas, sg);
        assert_eq!(done8, 1);
        assert!(!baker.has_pending_readbacks(sg));
        assert!(!mgr.is_gpu_tile_inflight(lkey));

        let got_rgba8 = mgr.get_valid_layer_tile(lkey).and_then(|c| c.rgba8).expect("GPU readback ingested into cpu_cache");
        let cpu_oracle = compose_world_layer_tile(
            &LayerTileComposeParams {
                index: &idx,
                key: lkey,
                scope_gen: sg,
                validated_seq: 1,
                elapsed_ms: 0,
                previews: &[],
                live_brush: None,
                live_blend: None,
                patch_assets: None,
                allow_parallel_brush: false,
                cancel: None,
            },
            &mut |_| Ok(None),
        )
        .unwrap()
        .rgba8
        .expect("CPU oracle non-empty");

        let max_diff = got_rgba8.iter().zip(cpu_oracle.iter()).map(|(&a, &b)| a.abs_diff(b)).max().unwrap_or(0);
        assert!(max_diff <= 2, "GPU tile baker vs CPU oracle max_diff={max_diff} > 2 LSB");

        baker.purge_pools();
        assert_eq!(baker.vram_bytes(), 0);
        assert!(health.wait(&rs.device, None), "{:?}", health.fault());
    }

    #[test]
    fn gpu_tile_baker_trl_chk_emit_reuse_budget_throttle_and_fault_recovery() {
        use crate::komaphone_world_gpu::compositor_shader::LayerStackSpec;
        use crate::komaphone_world_gpu::{InteractivePresentParams, WorldGpu};
        use photocraft_engine::scene::{Viewport, coordinates, shared::media::MediaFrame};
        use photocraft_engine::world_media::WorldRenderer;
        use photocraft_engine::world_tiles::RgbaFrame;

        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let mut gpu = WorldGpu::new_with_budget(&rs, photocraft_gpu::DeviceHealth::watch(&rs.device), TileBudget::conservative()).unwrap();
        if !gpu.gpu_brush_active() {
            return;
        }

        let cid = CanvasId::new(&hex(0xBC01)).unwrap();
        let author = OwnerId::new(&hex(0xBC02)).unwrap();
        let dev = DeviceId::new(&hex(0xBC03)).unwrap();
        let mut world = WorldState::new(cid, author, "GpuBaker TRL-CHK + Throttle + Fault".into()).unwrap();

        let make_s = |idx: u128, pts: Vec<[f64; 2]>, col: [f32; 4]| {
            let mut b: BrushSettings = presets::builtin().into_iter().find(|p| p.name == "Hard Round").unwrap().brush;
            b.size = 44.0;
            b.spacing = 0.5;
            b.color = col;
            b.opacity = col[3];
            b.smoothing.enabled = false;
            b.seed = (idx as u64).max(1);
            let mut sb = to_stroke_brush(&b, 1.0, false).unwrap();
            sb.mode = BrushBlendMode::Normal;
            Stroke {
                id: StrokeId::new(&hex(0xBC10 + idx)).unwrap(),
                canvas: cid,
                owner: author,
                revision: 0,
                anchor: RegionKey::default(),
                points: pts,
                width: 44.0,
                color: Srgba { rgba: col },
                erase: false,
                preserve_alpha: false,
                brush: Some(Box::new(sb)),
                samples: None,
                layer: 0,
            }
        };

        // 115 strokes spanning 4 tiles around origin (crosses two 50-op TRL-CHK rungs on every tile,
        // and exceeds conservative budget of 2 tiles/frame so `gpu_deferred` suppresses CPU workers!).
        for i in 0..115u128 {
            let t = (i % 10) as f64 * 24.0 - 110.0;
            let s = make_s(i, vec![[-180.0, t], [180.0, -t]], [((i % 7) as f32 + 1.0) / 8.0, 0.35, 0.65, 0.6]);
            let rev = world.revision + 1;
            let seq = world.next_sequence(dev).unwrap();
            world
                .apply(&AcceptedOp {
                    revision: rev,
                    op: WorldOp {
                        id: OpId::new(&hex(0xBD00 + i)).unwrap(),
                        canvas: cid,
                        author,
                        device: dev,
                        sequence: seq,
                        authority_epoch: 1,
                        action: Edit::AddStroke { stroke: s },
                    },
                })
                .unwrap();
        }

        let mut renderer = WorldRenderer::new(&world).unwrap();
        let mut mgr = WorldTileManager::new(TileBudget::conservative(), None);
        mgr.set_scope(ScopeKey::new(1, "https://baker-trlchk.invalid", author.as_str(), dev.as_str(), cid, None), Arc::clone(renderer.index()));
        let view = Viewport { camera: coordinates::home(cid), width: 512, height: 512 };
        let stack = LayerStackSpec::from_world(&world, 0, None, None);
        let mut resolve = |_: &MediaFrame| -> photocraft_engine::Result<Option<Arc<RgbaFrame>>> { Ok(None) };

        // Frame 1 (conservative budget = 2 tiles/frame across 4 visible tiles): bakes 2 on GPU, defers 2 without spinning CPU workers.
        gpu.present_interactive_layers(
            &mut mgr,
            InteractivePresentParams {
                view: &view,
                density: 1.0,
                elapsed_ms: 0,
                stack: &stack,
                active_layer: 0,
                previews: &[],
                live_tile_brush: None,
                live_blend: None,
                overlay: None,
                retain_stale_for_review: false,
            },
            &mut resolve,
        )
        .unwrap();
        assert_eq!(gpu.stats.gpu_baked_tiles, 2, "conservative mode must bake at most 2 tiles on Frame 1");
        assert!(gpu.has_throttled_gpu_work());
        assert!(gpu.gpu_brush_vram_bytes() > 0);
        let (d8, d16) = gpu.drain_gpu_readbacks_for_test(&mut mgr);
        assert_eq!(d8, 2);
        assert!(d16 >= 2, "115-op tile must emit >= 2 TRL-CHK Rgba16Unorm checkpoints, got {d16}");

        // Settle remaining 2 visible tiles on GPU.
        for _ in 0..8 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &view,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
                    active_layer: 0,
                    previews: &[],
                    live_tile_brush: None,
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr);
            if !gpu.stats.is_refining {
                break;
            }
        }
        assert!(gpu.stats.gpu_baked_tiles >= 4);
        assert!(gpu.stats.gpu_checkpoints_ingested >= 4);
        assert!(mgr.checkpoint_stats().resident_rungs >= 4);

        // Append stroke #116 above rung 100 -> GPU baker MUST reuse TRL-CHK rung (`milestone_hits > 0`)!
        let hits_before = mgr.checkpoint_stats().milestone_hits;
        let s_new = make_s(500, vec![[-80.0, -80.0], [80.0, 80.0]], [0.95, 0.15, 0.10, 0.90]);
        let rev = world.revision + 1;
        let seq = world.next_sequence(dev).unwrap();
        let ev = AcceptedOp {
            revision: rev,
            op: WorldOp {
                id: OpId::new(&hex(0xBF01)).unwrap(),
                canvas: cid,
                author,
                device: dev,
                sequence: seq,
                authority_epoch: 1,
                action: Edit::AddStroke { stroke: s_new },
            },
        };
        world.apply(&ev).unwrap();
        let delta = renderer.apply_accepted(&ev).unwrap();
        mgr.update_scene(Arc::clone(renderer.index()), &delta);
        for _ in 0..8 {
            gpu.present_interactive_layers(
                &mut mgr,
                InteractivePresentParams {
                    view: &view,
                    density: 1.0,
                    elapsed_ms: 0,
                    stack: &stack,
                    active_layer: 0,
                    previews: &[],
                    live_tile_brush: None,
                    live_blend: None,
                    overlay: None,
                    retain_stale_for_review: false,
                },
                &mut resolve,
            )
            .unwrap();
            let _ = gpu.drain_gpu_readbacks_for_test(&mut mgr);
            if !gpu.stats.is_refining {
                break;
            }
        }
        assert!(
            mgr.checkpoint_stats().milestone_hits > hits_before,
            "GPU baker must reuse TRL-CHK Rgba16Unorm milestone rungs on incremental edits: {:?}",
            mgr.checkpoint_stats()
        );

        // Simulate mid-session device fault -> clears all GPU brush pools & in-flight flags cleanly!
        gpu.on_device_fault(&mut mgr);
        assert!(!gpu.gpu_brush_active());
        assert_eq!(gpu.gpu_brush_vram_bytes(), 0);
        assert!(!gpu.has_pending_gpu_readbacks());
    }
}
