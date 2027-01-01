//! Direct `260×260` (`TILE_PHYSICAL`) per-layer CPU tile compositor, single-pass `f32`
//! CPU oracle compositor, Safe-GPU bottom-to-top W3C premultiplied layer stacker, and
//! isolated transparent-layer live overlay compositors.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{LayerBlendMode, MediaId, PatchId, SharedStroke};
use photocraft_scene::spatial::{TileKey, WorldRect, stroke_world_rect};
use photocraft_scene::{LAYER_COUNT, StrokeId};

use super::LayerTileKey;
use super::index::{ChronologicalKey, LayerTileQuery, SceneObject, SummaryEpoch, SummaryKey, TileQuery, WorldSceneIndex};
use crate::world_brush::{RasterizedBrushStroke, pack_world_layer_tile_rgba8, pack_world_tile_rgba8, to_color_blend_mode};
use crate::{EngineError, Result};

pub(super) const SIDE: usize = photocraft_scene::spatial::TILE_PHYSICAL as usize;
pub(super) const TILE_PIXELS: usize = SIDE * SIDE;
/// Cooperative cancellation check stride for dense direct stroke lists.
pub(super) const CANCEL_STROKE_STRIDE: usize = 32;

pub(super) fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

mod checkpoint;
mod decoder;
mod live;
mod render;
#[cfg(test)]
mod tests;

pub use checkpoint::{
    BakedCheckpointStats, BakedCheckpointStore, BakedLayerCheckpoint, CHECKPOINT_MIN_ITEMS, CHECKPOINT_RGBA16_BYTES, CHECKPOINT_RGBA16_LEN, CHECKPOINT_STRIDE,
    MAX_RUNGS_PER_TILE, SlotKind, TileCheckpointStack, pack_f32_to_rgba16, unpack_rgba16_to_f32,
};
pub use decoder::{DecodedPatchAsset, GrayFrame, PatchAssetResolver, RgbaFrame, decode_patch_asset_png, decode_patch_gray8_png, decode_patch_rgba8_png};
pub use live::{
    composite_fill_patch_onto_layer_rgba8, composite_live_blend_onto_layer_rgba8, composite_live_brush_onto_layer_rgba8, composite_previews_onto_layer_rgba8,
};
pub use render::blend_layer_pixel_over;

pub(crate) use checkpoint::{compute_prefix_fingerprint, item_max_rev, max_static_checkpointable_len, plan_snapshot_targets};
use live::{is_layer_tile_all_aliased, is_tile_all_aliased};
use render::{ItemRunCtx, blend_layer_over, composite_live_blend_in_tile, run_plan_items};

pub(crate) fn layer_tile_is_all_aliased(index: &WorldSceneIndex, query: &LayerTileQuery, previews: &[SharedStroke], layer: u8, has_live_blend: bool) -> bool {
    is_layer_tile_all_aliased(index, query, previews, layer, has_live_blend)
}

pub(crate) fn tile_physical_origin_ticks(tile: TileKey) -> (i128, i128, i128) {
    render::tile_origin_ticks(tile)
}

pub(crate) struct GpuPatchBounds {
    pub(crate) start_x: f64,
    pub(crate) start_y: f64,
    pub(crate) size_x: f64,
    pub(crate) size_y: f64,
    pub(crate) bounds: [u32; 4],
}

pub(crate) fn patch_tile_bounds_gpu(patch: &photocraft_scene::shared::RasterPatch, tile: TileKey) -> Result<Option<GpuPatchBounds>> {
    Ok(render::patch_tile_bounds(patch, tile)?.map(|b| GpuPatchBounds {
        start_x: b.start_x,
        start_y: b.start_y,
        size_x: b.size_x,
        size_y: b.size_y,
        bounds: [b.x0 as u32, b.y0 as u32, b.x1 as u32, b.y1 as u32],
    }))
}

/// Live in-progress color-smudge / blender preview composited inside `layer` via exact
/// bilinear premultiplied replace-lerp (`out = dst * (1 - m) + patch_premul * m`).
#[derive(Clone, Copy)]
pub struct LiveBlendPreview<'a> {
    pub layer: u8,
    pub world_rect: WorldRect,
    pub pixel_w: u32,
    pub pixel_h: u32,
    /// Premultiplied RGBA `[r*a, g*a, b*a, a]` per pixel (`pixel_w * pixel_h`).
    pub premul_rgba: &'a [[f32; 4]],
    /// Effective coverage mask in `0.0..=1.0` per pixel (`pixel_w * pixel_h`).
    pub mask: &'a [f32],
}

/// Output of composing a single flattened `260×260` world tile (CPU oracle).
pub struct TileComposeResult {
    pub rgba8: Vec<u8>,
    pub pending_assets: BTreeSet<AssetHash>,
    pub device_layers: usize,
    pub rendered_objects: usize,
    pub cancelled: bool,
    pub used_stale_base: bool,
}

/// Parameters for composing one isolated raw `260×260` per-layer tile (`key.layer` only,
/// rasterized onto transparent `[0.0; 4]` with NO layer opacity, blend mode, or white paper).
pub struct LayerTileComposeParams<'a> {
    pub index: &'a WorldSceneIndex,
    pub key: LayerTileKey,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub elapsed_ms: u64,
    pub previews: &'a [SharedStroke],
    pub live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    pub live_blend: Option<LiveBlendPreview<'a>>,
    pub patch_assets: Option<&'a PatchAssetResolver<'a>>,
    pub allow_parallel_brush: bool,
    pub cancel: Option<&'a AtomicBool>,
}

/// Output of composing one isolated `260×260` per-layer tile.
pub struct LayerTileComposeResult {
    /// `None` iff all `260×260` pixels quantize to `alpha == 0` (verified transparent empty).
    pub rgba8: Option<Vec<u8>>,
    pub pending_assets: BTreeSet<AssetHash>,
    pub rendered_objects: usize,
    pub cancelled: bool,
    pub used_stale_base: bool,
}

#[derive(Clone)]
pub(crate) enum PlanItem {
    DirectStroke(StrokeId),
    DirectMedia(MediaId),
    DirectPatch(PatchId),
    Summary(SummaryKey, SummaryEpoch),
    PreviewStroke(usize),
}

#[derive(Default)]
pub(crate) struct LayerPlan {
    pub(crate) items: Vec<(ChronologicalKey, PlanItem)>,
    pub(crate) has_live_blend: bool,
}

struct TilePlan {
    layers: [LayerPlan; LAYER_COUNT],
    /// Visible, non-empty layer indices ordered bottom-to-top per `world.layer_order`.
    active_order: Vec<u8>,
}

impl TilePlan {
    fn count_distinct_devices(&self) -> usize {
        let mut devs = BTreeSet::new();
        let mut has_summary = false;
        for &l in &self.active_order {
            if let Some(lp) = self.layers.get(usize::from(l)) {
                for (ckey, _) in &lp.items {
                    if let Some(d) = ckey.device {
                        devs.insert(d);
                    } else {
                        has_summary = true;
                    }
                }
            }
        }
        devs.len().max(usize::from(has_summary))
    }
}

/// Optional dynamic overlay and visibility inputs for composing one flattened `260×260` oracle tile.
pub struct TileComposeParams<'a> {
    pub index: &'a WorldSceneIndex,
    pub tile: TileKey,
    pub scope_gen: u64,
    pub validated_seq: u64,
    pub elapsed_ms: u64,
    /// Personal layer-hide bitmask (bit `L` set = layer `L` hidden locally; `0` = all visible).
    pub hidden_layers: u8,
    pub previews: &'a [SharedStroke],
    pub live_brush: Option<(StrokeId, &'a RasterizedBrushStroke)>,
    pub live_blend: Option<LiveBlendPreview<'a>>,
    pub patch_assets: Option<&'a PatchAssetResolver<'a>>,
    pub allow_parallel_brush: bool,
    pub cancel: Option<&'a AtomicBool>,
}

/// Parameters for composing a subset of layers into premultiplied `[f32; 4]` (used for
/// single-layer or all-visible-layers Blender, Paint Bucket, and Eyedropper tile capture).
pub struct TileSubsetParams<'a> {
    pub index: &'a WorldSceneIndex,
    pub tile: TileKey,
    pub elapsed_ms: u64,
    /// Bitmask of layers to INCLUDE (`1 << layer`).
    pub layer_mask: u8,
    /// `true`: composite onto opaque white paper `[1.0; 4]`; `false`: composite onto transparent `[0.0; 4]`.
    pub opaque_paper: bool,
    /// `true`: apply shared `world.layers[L].opacity`; `false`: keep raw unscaled layer buffer
    /// (for capturing a single layer `L` to blend without double-applying `L`'s opacity).
    pub apply_layer_opacity: bool,
    pub patch_assets: Option<&'a PatchAssetResolver<'a>>,
    pub cancel: Option<&'a AtomicBool>,
}

/// Compose one isolated `260×260` per-layer tile (`params.key.layer` only) onto transparent
/// `[0.0, 0.0, 0.0, 0.0]` premultiplied `Rgba8Unorm` without applying layer opacity, layer blend
/// mode, personal hide flags, or white paper.
/// Returns `rgba8: None` when the layer tile has no content or all pixels quantize to `alpha == 0`.
pub fn compose_world_layer_tile(
    params: &LayerTileComposeParams<'_>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<LayerTileComposeResult> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_layer_result());
    }
    let layer_id = params.key.layer;
    if usize::from(layer_id) >= LAYER_COUNT {
        return Err(err("LayerTileKey layer index out of bounds"));
    }
    let query = params.index.query_tile_layer(params.key.tile, layer_id);
    compose_world_layer_tile_with_query(params, &query, resolve_media)
}

/// Optional baked history checkpoint store & mode passed into [`compose_world_layer_tile_with_checkpoints`].
#[derive(Clone, Copy)]
pub struct LayerTileCheckpointCtx<'a> {
    pub store: &'a Mutex<BakedCheckpointStore>,
    pub is_review: bool,
}

/// Compose one isolated `260×260` per-layer tile reusing a caller-precomputed [`LayerTileQuery`]
/// for `(params.key.tile, params.key.layer)` so callers that already queried the spatial index
/// (e.g. for content hashing / disk cache lookup) avoid repeating the exact same spatial query.
pub fn compose_world_layer_tile_with_query(
    params: &LayerTileComposeParams<'_>,
    query: &LayerTileQuery,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<LayerTileComposeResult> {
    compose_world_layer_tile_with_checkpoints(params, query, None, resolve_media)
}

/// Compose one isolated `260×260` per-layer tile reusing a caller-precomputed [`LayerTileQuery`]
/// and an optional [`BakedCheckpointStore`] for `TRL-CHK` milestone rungs and `REV-01` incremental
/// Review forward stamping.
pub fn compose_world_layer_tile_with_checkpoints(
    params: &LayerTileComposeParams<'_>,
    query: &LayerTileQuery,
    checkpoints: Option<LayerTileCheckpointCtx<'_>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<LayerTileComposeResult> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_layer_result());
    }
    let layer_id = params.key.layer;
    if usize::from(layer_id) >= LAYER_COUNT {
        return Err(err("LayerTileKey layer index out of bounds"));
    }
    if query.layer != layer_id {
        return Err(err("Precomputed LayerTileQuery layer does not match LayerTileKey"));
    }
    let tile_rect = params.key.tile.physical_rect();
    let plan = build_single_layer_plan(params, query, tile_rect)?;
    if plan.items.is_empty() && !plan.has_live_blend {
        if let Some(ckpt_ctx) = checkpoints
            && ckpt_ctx.is_review
        {
            ckpt_ctx.store.lock().unwrap_or_else(PoisonError::into_inner).remove_review_head(params.scope_gen, params.key);
        }
        return Ok(LayerTileComposeResult { rgba8: None, pending_assets: BTreeSet::new(), rendered_objects: 0, cancelled: false, used_stale_base: false });
    }

    let target_rev = params.index.world().revision;
    let static_len = if checkpoints.is_some() { max_static_checkpointable_len(params.index, &plan.items, params.live_brush.map(|(id, _)| id)) } else { 0 };
    let mut prefix_max_revs = Vec::new();
    if checkpoints.is_some() && static_len > 0 {
        prefix_max_revs.reserve(static_len);
        let mut running_max = 0u64;
        for (ckey, item) in plan.items.iter().take(static_len) {
            running_max = running_max.max(item_max_rev(*ckey, item));
            prefix_max_revs.push(running_max);
        }
    }

    let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut start_idx = 0usize;
    let mut matched_checkpoint = false;
    let mut can_store_checkpoints = false;
    let mut scope_active = false;

    if let Some(ckpt_ctx) = checkpoints {
        let candidate_info =
            ckpt_ctx.store.lock().unwrap_or_else(PoisonError::into_inner).candidate_descriptors(params.scope_gen, params.key, ckpt_ctx.is_review, target_rev);
        if let Some((can_store, candidates)) = candidate_info {
            scope_active = true;
            can_store_checkpoints = can_store;
            for cand in candidates {
                if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Ok(cancelled_layer_result());
                }
                let prefix_len = plan.items.partition_point(|(ckey, _)| ckey.created_rev <= cand.cutoff_rev);
                if prefix_len == 0 || prefix_len != cand.prefix_len || prefix_len > static_len {
                    continue;
                }
                if prefix_max_revs.get(prefix_len - 1).is_none_or(|&max_r| max_r > cand.cutoff_rev) {
                    continue;
                }
                if prefix_len < plan.items.len() && plan.items.get(prefix_len).is_none_or(|(next_k, _)| cand.cutoff_rev >= next_k.created_rev) {
                    continue;
                }
                let Some(prefix_slice) = plan.items.get(..prefix_len) else {
                    continue;
                };
                let fp = compute_prefix_fingerprint(params.index, params.key, prefix_slice, cand.cutoff_rev);
                if fp != cand.prefix_fingerprint {
                    continue;
                }
                let fetched =
                    ckpt_ctx.store.lock().unwrap_or_else(PoisonError::into_inner).fetch_verified(params.scope_gen, params.key, cand.slot, cand.cutoff_rev, fp);
                if let Some((rgba16, prefix_rendered)) = fetched {
                    unpack_rgba16_to_f32(&rgba16, &mut scratch);
                    start_idx = prefix_len;
                    rendered_objects = prefix_rendered;
                    matched_checkpoint = true;
                    break;
                }
            }
            if !matched_checkpoint && (ckpt_ctx.is_review || plan.items.len() >= CHECKPOINT_MIN_ITEMS) {
                ckpt_ctx.store.lock().unwrap_or_else(PoisonError::into_inner).record_miss(params.scope_gen);
            }
        }
    }

    let targets = if let Some(ckpt_ctx) = checkpoints
        && scope_active
        && can_store_checkpoints
    {
        plan_snapshot_targets(&plan.items, static_len, &prefix_max_revs, start_idx, matched_checkpoint, ckpt_ctx.is_review, target_rev)
    } else {
        Vec::new()
    };

    let run_ctx = ItemRunCtx {
        index: params.index,
        tile: params.key.tile,
        elapsed_ms: params.elapsed_ms,
        previews: params.previews,
        live_brush: params.live_brush,
        patch_assets: params.patch_assets,
        allow_parallel_brush: params.allow_parallel_brush,
        cancel: params.cancel,
    };

    let mut pending_snapshots: Vec<(SlotKind, BakedLayerCheckpoint, usize)> = Vec::with_capacity(targets.len());
    let mut cursor = start_idx;
    let mut t_idx = 0usize;
    while t_idx < targets.len() {
        let Some(bp) = targets.get(t_idx).map(|t| t.prefix_len) else {
            break;
        };
        if bp > cursor {
            let Some(seg) = plan.items.get(cursor..bp) else {
                return Err(err("Checkpoint plan segment out of bounds"));
            };
            let ok = run_plan_items(&run_ctx, seg, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
            if !ok || params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Ok(cancelled_layer_result());
            }
            cursor = bp;
        }
        let mut group_end = t_idx + 1;
        while targets.get(group_end).is_some_and(|t| t.prefix_len == bp) {
            group_end += 1;
        }
        if pending_assets.is_empty() && !params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let rgba16 = Arc::new(pack_f32_to_rgba16(&scratch));
            let Some(prefix_slice) = plan.items.get(..bp) else {
                return Err(err("Checkpoint prefix slice out of bounds"));
            };
            let mut cached_fp: Option<(u64, [u8; 32])> = None;
            for target in targets.get(t_idx..group_end).unwrap_or(&[]) {
                let fp = match cached_fp {
                    Some((rev, fp)) if rev == target.cutoff_rev => fp,
                    _ => {
                        let computed = compute_prefix_fingerprint(params.index, params.key, prefix_slice, target.cutoff_rev);
                        cached_fp = Some((target.cutoff_rev, computed));
                        computed
                    }
                };
                pending_snapshots.push((
                    target.slot,
                    BakedLayerCheckpoint { cutoff_rev: target.cutoff_rev, prefix_len: bp, prefix_fingerprint: fp, rgba16: Arc::clone(&rgba16) },
                    rendered_objects,
                ));
            }
        }
        t_idx = group_end;
    }

    if cursor < plan.items.len() {
        let Some(tail) = plan.items.get(cursor..) else {
            return Err(err("Checkpoint tail slice out of bounds"));
        };
        let ok = run_plan_items(&run_ctx, tail, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
        if !ok || params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(cancelled_layer_result());
        }
    }

    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_layer_result());
    }

    if let Some(ckpt_ctx) = checkpoints
        && scope_active
    {
        let tail_replayed = plan.items.len().saturating_sub(start_idx);
        let mut store = ckpt_ctx.store.lock().unwrap_or_else(PoisonError::into_inner);
        store.record_tail_replayed(params.scope_gen, tail_replayed);
        for (slot, ckpt, rendered) in pending_snapshots {
            store.insert_with_rendered_objects(params.scope_gen, params.key, slot, ckpt, rendered);
        }
    }

    if let Some(live) = params.live_blend
        && plan.has_live_blend
    {
        let lock_alpha = params.index.world().layers.get(usize::from(layer_id)).is_some_and(|l| l.lock_alpha);
        composite_live_blend_in_tile(&live, params.key.tile, &mut scratch, lock_alpha);
        rendered_objects = rendered_objects.saturating_add(1);
    }
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_layer_result());
    }
    let all_aliased = is_layer_tile_all_aliased(params.index, query, params.previews, layer_id, plan.has_live_blend);
    let rgba8 = pack_world_layer_tile_rgba8(params.key.tile, layer_id, &scratch, all_aliased);
    Ok(LayerTileComposeResult { rgba8, pending_assets, rendered_objects, cancelled: false, used_stale_base: false })
}

/// Bottom-to-top CPU W3C premultiplied layer stacker over opaque white paper `[1.0; 4]`.
/// Consumes isolated premultiplied `260×260` RGBA8 per-layer tiles and produces a flattened
/// premultiplied `Rgba8Unorm` tile matching the GPU 16-mode compositor and single-pass CPU oracle
/// within `<= 1` LSB. Used by Safe-GPU (`CpuTilePresenter`) and GPU parity tests.
pub fn flatten_layer_tiles_cpu(tile: TileKey, layers: &[(LayerBlendMode, f32, &[u8])], all_aliased: bool) -> Vec<u8> {
    let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
    let expected_bytes = TILE_PIXELS * 4;
    for &(mode, opacity, rgba8) in layers {
        let op = opacity.clamp(0.0, 1.0);
        if op <= 0.0 || rgba8.len() != expected_bytes {
            continue;
        }
        if mode.is_normal() {
            for (d, p) in output.iter_mut().zip(rgba8.as_chunks::<4>().0) {
                let a = p[3];
                if a == 0 {
                    continue;
                }
                let sa = (f32::from(a) / 255.0 * op).clamp(0.0, 1.0);
                let inv = 1.0 - sa;
                let out_a = (sa + d[3] * inv).clamp(0.0, 1.0);
                d[0] = ((f32::from(p[0]) / 255.0) * op + d[0] * inv).clamp(0.0, out_a);
                d[1] = ((f32::from(p[1]) / 255.0) * op + d[1] * inv).clamp(0.0, out_a);
                d[2] = ((f32::from(p[2]) / 255.0) * op + d[2] * inv).clamp(0.0, out_a);
                d[3] = out_a;
            }
        } else {
            let color_mode = to_color_blend_mode(mode);
            for (d, p) in output.iter_mut().zip(rgba8.as_chunks::<4>().0) {
                if p[3] == 0 {
                    continue;
                }
                let src = [f32::from(p[0]) / 255.0, f32::from(p[1]) / 255.0, f32::from(p[2]) / 255.0, f32::from(p[3]) / 255.0];
                blend_layer_pixel_over(d, src, color_mode, op);
            }
        }
    }
    pack_world_tile_rgba8(tile, &output, all_aliased)
}

/// Compose a specific subset of layers for one `260×260` tile into premultiplied `[f32; 4]`.
pub fn compose_world_tile_subset(
    params: &TileSubsetParams<'_>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<(Vec<[f32; 4]>, BTreeSet<AssetHash>)> {
    let hidden_layers = !params.layer_mask;
    let tile_params = TileComposeParams {
        index: params.index,
        tile: params.tile,
        scope_gen: 0,
        validated_seq: 0,
        elapsed_ms: params.elapsed_ms,
        hidden_layers,
        previews: &[],
        live_brush: None,
        live_blend: None,
        patch_assets: params.patch_assets,
        allow_parallel_brush: false,
        cancel: params.cancel,
    };
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(&tile_params, &query, tile_rect, params.apply_layer_opacity)?;
    let mut output = if params.opaque_paper { vec![[1.0f32; 4]; TILE_PIXELS] } else { vec![[0.0f32; 4]; TILE_PIXELS] };
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
    let world = params.index.world();
    let run_ctx = ItemRunCtx {
        index: params.index,
        tile: params.tile,
        elapsed_ms: params.elapsed_ms,
        previews: &[],
        live_brush: None,
        patch_assets: params.patch_assets,
        allow_parallel_brush: false,
        cancel: params.cancel,
    };
    for &layer_id in &plan.active_order {
        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok((Vec::new(), pending_assets));
        }
        scratch.fill([0.0; 4]);
        let Some(lp) = plan.layers.get(usize::from(layer_id)) else {
            continue;
        };
        let ok = run_plan_items(&run_ctx, &lp.items, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
        if !ok {
            return Ok((Vec::new(), pending_assets));
        }
        let (mode, op) = if params.apply_layer_opacity {
            world.layers.get(usize::from(layer_id)).map_or((LayerBlendMode::Normal, 1.0), |l| (l.blend_mode, l.opacity))
        } else {
            (LayerBlendMode::Normal, 1.0)
        };
        blend_layer_over(&mut output, &scratch, mode, op);
    }
    Ok((output, pending_assets))
}

/// Pure single-pass `f32` CPU oracle compositor across all 8 layers in `world.layer_order`.
/// Retained for parity tests, exports verification, and blocking reference checks.
pub fn compose_world_tile(
    params: &TileComposeParams<'_>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(params, &query, tile_rect, true)?;
    if plan.active_order.is_empty() {
        return Ok(TileComposeResult {
            rgba8: vec![255u8; TILE_PIXELS * 4],
            pending_assets: BTreeSet::new(),
            device_layers: 0,
            rendered_objects: 0,
            cancelled: false,
            used_stale_base: false,
        });
    }

    let device_layers = plan.count_distinct_devices();
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
    let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
    let world = params.index.world();
    let run_ctx = ItemRunCtx {
        index: params.index,
        tile: params.tile,
        elapsed_ms: params.elapsed_ms,
        previews: params.previews,
        live_brush: params.live_brush,
        patch_assets: params.patch_assets,
        allow_parallel_brush: params.allow_parallel_brush,
        cancel: params.cancel,
    };

    for &layer_id in &plan.active_order {
        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(cancelled_result());
        }
        scratch.fill([0.0; 4]);
        let Some(lp) = plan.layers.get(usize::from(layer_id)) else {
            continue;
        };
        let ok = run_plan_items(&run_ctx, &lp.items, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
        if !ok {
            return Ok(cancelled_result());
        }
        if let Some(live) = params.live_blend
            && live.layer == layer_id
        {
            let live_preserve_alpha = world.layers.get(usize::from(layer_id)).is_some_and(|l| l.lock_alpha);
            composite_live_blend_in_tile(&live, params.tile, &mut scratch, live_preserve_alpha);
            rendered_objects = rendered_objects.saturating_add(1);
        }
        let (mode, op) = world.layers.get(usize::from(layer_id)).map_or((LayerBlendMode::Normal, 1.0), |l| (l.blend_mode, l.opacity));
        blend_layer_over(&mut output, &scratch, mode, op);
    }

    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews, params.live_blend.is_some());
    let rgba8 = pack_world_tile_rgba8(params.tile, &output, all_aliased);
    Ok(TileComposeResult { rgba8, pending_assets, device_layers, rendered_objects, cancelled: false, used_stale_base: false })
}

fn cancelled_result() -> TileComposeResult {
    TileComposeResult { rgba8: Vec::new(), pending_assets: BTreeSet::new(), device_layers: 0, rendered_objects: 0, cancelled: true, used_stale_base: false }
}

fn cancelled_layer_result() -> LayerTileComposeResult {
    LayerTileComposeResult { rgba8: None, pending_assets: BTreeSet::new(), rendered_objects: 0, cancelled: true, used_stale_base: false }
}

fn preview_base_rev(index: &WorldSceneIndex) -> u64 {
    let world = index.world();
    world
        .revision
        .max(world.strokes.values().map(|s| s.created_revision).max().unwrap_or(0))
        .max(world.media.values().map(|m| m.created_revision).max().unwrap_or(0))
        .max(world.patches.values().map(|p| p.created_revision).max().unwrap_or(0))
        .saturating_add(1)
}

pub(crate) fn build_single_layer_plan(params: &LayerTileComposeParams<'_>, query: &LayerTileQuery, tile_rect: WorldRect) -> Result<LayerPlan> {
    let index = params.index;
    let world = index.world();
    let layer_id = params.key.layer;
    let mut lp = LayerPlan::default();
    let mut direct_revs: Vec<(u64, WorldRect)> = Vec::with_capacity(query.direct.len());

    for &obj in &query.direct {
        let Some(entry) = index.entry(obj) else { continue };
        if entry.layer != layer_id {
            continue;
        }
        match obj {
            SceneObject::Stroke(id) => {
                lp.items.push((ChronologicalKey::stroke(entry.created_rev, entry.device, id), PlanItem::DirectStroke(id)));
                direct_revs.push((entry.created_rev, entry.rect));
            }
            SceneObject::Media(id) => {
                lp.items.push((ChronologicalKey::media(entry.created_rev, entry.device, id), PlanItem::DirectMedia(id)));
                direct_revs.push((entry.created_rev, entry.rect));
            }
            SceneObject::Patch(id) => {
                lp.items.push((ChronologicalKey::patch(entry.created_rev, entry.device, id), PlanItem::DirectPatch(id)));
                direct_revs.push((entry.created_rev, entry.rect));
            }
        }
    }

    for (skey, epoch) in &query.summaries {
        if epoch.layer != layer_id {
            continue;
        }
        let srect = skey.world_rect();
        let mut splits = Vec::new();
        for &(rev, drect) in &direct_revs {
            if rev > epoch.min_rev && rev < epoch.max_rev && drect.intersects(&srect) {
                splits.push(rev);
            }
        }
        if splits.is_empty() {
            lp.items.push((ChronologicalKey::summary(epoch.min_rev, *skey), PlanItem::Summary(*skey, epoch.clone())));
        } else {
            splits.sort_unstable();
            splits.dedup();
            for sub_epoch in index.split_summary_epochs_for_layer(*skey, layer_id, &splits) {
                lp.items.push((ChronologicalKey::summary(sub_epoch.min_rev, *skey), PlanItem::Summary(*skey, sub_epoch)));
            }
        }
    }

    if !params.previews.is_empty() {
        let base_rev = preview_base_rev(index);
        for (pidx, shared) in params.previews.iter().enumerate() {
            if !shared.visible || shared.stroke.layer != layer_id || world.strokes.contains_key(&shared.stroke.id) {
                continue;
            }
            let rect = stroke_world_rect(&shared.stroke).map_err(|e| err(e.to_string()))?;
            if !rect.intersects(&tile_rect) {
                continue;
            }
            let rev = base_rev.max(shared.created_revision);
            lp.items.push((ChronologicalKey::preview(rev, shared.device, shared.stroke.id), PlanItem::PreviewStroke(pidx)));
        }
    }

    if let Some(live) = params.live_blend
        && live.layer == layer_id
        && live.world_rect.intersects(&tile_rect)
    {
        lp.has_live_blend = true;
    }

    if !lp.items.is_empty() {
        lp.items.sort_by_key(|(k, _)| *k);
    }
    Ok(lp)
}

/// Rasterize one sub-pixel [`SummaryEpoch`] into a tight premultiplied RGBA8 bounding rect
/// inside `tile` (`0..=260`) for GPU `cs_composite_rect_item` (`TRL-09-B`), matching
/// `composite_summary_in_tile` verbatim.
pub(crate) fn rasterize_summary_to_gpu_rect(skey: SummaryKey, epoch: &SummaryEpoch, tile: TileKey) -> Option<([u32; 4], Arc<RgbaFrame>)> {
    let (ox, oy, pt) = render::tile_origin_ticks(tile);
    let pt_f = pt as f64;
    if pt_f <= 0.0 || epoch.cells.is_empty() {
        return None;
    }
    let tile_f = f64::from(photocraft_scene::spatial::TILE_PHYSICAL);
    let mut min_x = SIDE;
    let mut min_y = SIDE;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for &(sub_idx, px) in &epoch.cells {
        if px[3] <= 0.0 {
            continue;
        }
        let rect = skey.subcell_rect(sub_idx);
        let sx0 = ((rect.min_x - ox) as f64 / pt_f).clamp(0.0, tile_f);
        let sy0 = ((rect.min_y - oy) as f64 / pt_f).clamp(0.0, tile_f);
        let sx1 = ((rect.max_x - ox) as f64 / pt_f).clamp(0.0, tile_f);
        let sy1 = ((rect.max_y - oy) as f64 / pt_f).clamp(0.0, tile_f);
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        min_x = min_x.min(sx0.floor() as usize);
        min_y = min_y.min(sy0.floor() as usize);
        max_x = max_x.max((sx1.ceil() as usize).min(SIDE));
        max_y = max_y.max((sy1.ceil() as usize).min(SIDE));
    }
    if min_x >= max_x || min_y >= max_y {
        return None;
    }
    let bw = max_x - min_x;
    let bh = max_y - min_y;
    let mut accum = vec![[0.0f32; 4]; bw.saturating_mul(bh)];
    for &(sub_idx, px) in &epoch.cells {
        if px[3] <= 0.0 {
            continue;
        }
        let rect = skey.subcell_rect(sub_idx);
        let sx0 = ((rect.min_x - ox) as f64 / pt_f).clamp(0.0, tile_f);
        let sy0 = ((rect.min_y - oy) as f64 / pt_f).clamp(0.0, tile_f);
        let sx1 = ((rect.max_x - ox) as f64 / pt_f).clamp(0.0, tile_f);
        let sy1 = ((rect.max_y - oy) as f64 / pt_f).clamp(0.0, tile_f);
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        let ix0 = (sx0.floor() as usize).max(min_x);
        let ix1 = (sx1.ceil() as usize).min(max_x);
        let iy0 = (sy0.floor() as usize).max(min_y);
        let iy1 = (sy1.ceil() as usize).min(max_y);
        for py in iy0..iy1 {
            let oy_frac = (sy1.min((py + 1) as f64) - sy0.max(py as f64)).clamp(0.0, 1.0) as f32;
            let row = (py - min_y) * bw;
            for pxx in ix0..ix1 {
                let ox_frac = (sx1.min((pxx + 1) as f64) - sx0.max(pxx as f64)).clamp(0.0, 1.0) as f32;
                let w = ox_frac * oy_frac;
                if w <= 0.0 {
                    continue;
                }
                let sa = (px[3] * w).clamp(0.0, 1.0);
                let inv = 1.0 - sa;
                if let Some(dst) = accum.get_mut(row + (pxx - min_x)) {
                    dst[0] = (px[0] * w + dst[0] * inv).clamp(0.0, 1.0);
                    dst[1] = (px[1] * w + dst[1] * inv).clamp(0.0, 1.0);
                    dst[2] = (px[2] * w + dst[2] * inv).clamp(0.0, 1.0);
                    dst[3] = (sa + dst[3] * inv).clamp(0.0, 1.0);
                }
            }
        }
    }
    let mut rgba = vec![0u8; bw.saturating_mul(bh).saturating_mul(4)];
    let mut any_nonzero = false;
    for (src, dst) in accum.iter().zip(rgba.as_chunks_mut::<4>().0.iter_mut()) {
        if src[3] <= 0.0 {
            continue;
        }
        let a = (src[3].clamp(0.0, 1.0) * 255.0).round() as u8;
        if a == 0 {
            continue;
        }
        any_nonzero = true;
        dst[0] = ((src[0].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        dst[1] = ((src[1].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        dst[2] = ((src[2].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        dst[3] = a;
    }
    any_nonzero.then(|| ([min_x as u32, min_y as u32, max_x as u32, max_y as u32], Arc::new(RgbaFrame { width: bw as u32, height: bh as u32, rgba })))
}

fn build_layered_plan(params: &TileComposeParams<'_>, query: &TileQuery, tile_rect: WorldRect, filter_zero_opacity: bool) -> Result<TilePlan> {
    let index = params.index;
    let world = index.world();
    let mut visible_mask = 0u8;
    for l in 0..LAYER_COUNT {
        let hidden = (params.hidden_layers & (1u8 << l)) != 0;
        let op_visible = !filter_zero_opacity || world.layers.get(l).is_some_and(|layer| layer.opacity > 0.0);
        if !hidden && op_visible {
            visible_mask |= 1u8 << l;
        }
    }

    let mut layers: [LayerPlan; LAYER_COUNT] = std::array::from_fn(|_| LayerPlan::default());
    let mut direct_revs: [Vec<(u64, WorldRect)>; LAYER_COUNT] = std::array::from_fn(|_| Vec::new());

    for &obj in &query.direct {
        let Some(entry) = index.entry(obj) else { continue };
        let l = usize::from(entry.layer);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        let Some(lp) = layers.get_mut(l) else { continue };
        let Some(revs) = direct_revs.get_mut(l) else { continue };
        match obj {
            SceneObject::Stroke(id) => {
                lp.items.push((ChronologicalKey::stroke(entry.created_rev, entry.device, id), PlanItem::DirectStroke(id)));
                revs.push((entry.created_rev, entry.rect));
            }
            SceneObject::Media(id) => {
                lp.items.push((ChronologicalKey::media(entry.created_rev, entry.device, id), PlanItem::DirectMedia(id)));
                revs.push((entry.created_rev, entry.rect));
            }
            SceneObject::Patch(id) => {
                lp.items.push((ChronologicalKey::patch(entry.created_rev, entry.device, id), PlanItem::DirectPatch(id)));
                revs.push((entry.created_rev, entry.rect));
            }
        }
    }

    for (skey, epoch) in &query.summaries {
        let l = usize::from(epoch.layer);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        let srect = skey.world_rect();
        let mut splits = Vec::new();
        if let Some(revs) = direct_revs.get(l) {
            for &(rev, drect) in revs {
                if rev > epoch.min_rev && rev < epoch.max_rev && drect.intersects(&srect) {
                    splits.push(rev);
                }
            }
        }
        let Some(lp) = layers.get_mut(l) else { continue };
        if splits.is_empty() {
            lp.items.push((ChronologicalKey::summary(epoch.min_rev, *skey), PlanItem::Summary(*skey, epoch.clone())));
        } else {
            splits.sort_unstable();
            splits.dedup();
            for sub_epoch in index.split_summary_epochs_for_layer(*skey, epoch.layer, &splits) {
                lp.items.push((ChronologicalKey::summary(sub_epoch.min_rev, *skey), PlanItem::Summary(*skey, sub_epoch)));
            }
        }
    }

    if !params.previews.is_empty() {
        let base_rev = preview_base_rev(index);
        for (pidx, shared) in params.previews.iter().enumerate() {
            if !shared.visible || world.strokes.contains_key(&shared.stroke.id) {
                continue;
            }
            let l = usize::from(shared.stroke.layer);
            if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
                continue;
            }
            let rect = stroke_world_rect(&shared.stroke).map_err(|e| err(e.to_string()))?;
            if !rect.intersects(&tile_rect) {
                continue;
            }
            if let Some(lp) = layers.get_mut(l) {
                let rev = base_rev.max(shared.created_revision);
                lp.items.push((ChronologicalKey::preview(rev, shared.device, shared.stroke.id), PlanItem::PreviewStroke(pidx)));
            }
        }
    }

    if let Some(live) = params.live_blend {
        let l = usize::from(live.layer);
        if l < LAYER_COUNT
            && (visible_mask & (1u8 << l)) != 0
            && live.world_rect.intersects(&tile_rect)
            && let Some(lp) = layers.get_mut(l)
        {
            lp.has_live_blend = true;
        }
    }

    let mut active_order = Vec::with_capacity(LAYER_COUNT);
    for &layer_id in &world.layer_order {
        let l = usize::from(layer_id);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        if let Some(lp) = layers.get_mut(l)
            && (!lp.items.is_empty() || lp.has_live_blend)
        {
            lp.items.sort_by_key(|(k, _)| *k);
            active_order.push(layer_id);
        }
    }

    Ok(TilePlan { layers, active_order })
}
