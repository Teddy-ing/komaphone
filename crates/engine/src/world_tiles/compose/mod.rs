//! Direct `260×260` (`TILE_PHYSICAL`) CPU tile compositor with 8-layer stacking
//! (`layer_order`, shared per-layer opacity, personal `hidden_layers`), per-layer
//! chronological shared-paper compositing, bilinear `RasterPatch` (`Blend` & `Fill`)
//! and `LiveBlendPreview` compositing, straddling summary epoch ordering, and
//! 3-band `DynamicSplitCache` (Below-L, Layer-L prefix, Above-L) for 60 fps live
//! drawing/blending underneath higher layers.
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{LayerBlendMode, MediaId, PatchId, PatchKind, SharedStroke};
use photocraft_scene::spatial::{TileKey, WorldRect, stroke_world_rect};
use photocraft_scene::{LAYER_COUNT, StrokeId};

use super::index::{ChronologicalKey, SceneObject, SummaryEpoch, SummaryKey, TileQuery, WorldSceneIndex};
use crate::world_brush::{RasterizedBrushStroke, pack_world_tile_rgba8};
use crate::{EngineError, Result};

pub(super) const SIDE: usize = photocraft_scene::spatial::TILE_PHYSICAL as usize;
pub(super) const TILE_PIXELS: usize = SIDE * SIDE;
pub(super) const BAND_BYTES: usize = TILE_PIXELS * std::mem::size_of::<[f32; 4]>();
/// Cooperative cancellation check stride for dense direct stroke lists.
pub(super) const CANCEL_STROKE_STRIDE: usize = 32;

pub(super) fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

mod decoder;
mod live;
mod render;
mod split_cache;
#[cfg(test)]
mod tests;

pub use decoder::{DecodedPatchAsset, GrayFrame, PatchAssetResolver, RgbaFrame, decode_patch_asset_png, decode_patch_gray8_png, decode_patch_rgba8_png};
pub(crate) use live::{LiveColdBase, compose_world_tile_nonblocking_live, warm_dynamic_split_bands};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use render::blend_layer_pixel_over;
pub use split_cache::DynamicSplitCache;

use live::is_tile_all_aliased;

use render::{blend_layer_over, composite_live_blend_in_tile, run_plan_items, src_over_layer};
use split_cache::{
    SplitBandKey, SplitCacheRef, hash_layer_accepted_anim, hash_layer_accepted_static_sig, hash_layer_group, hash_layer_static_run, split_order_around,
};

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

/// Output of composing a single `260×260` world tile.
pub struct TileComposeResult {
    pub rgba8: Vec<u8>,
    pub pending_assets: BTreeSet<AssetHash>,
    pub device_layers: usize,
    pub rendered_objects: usize,
    pub cancelled: bool,
    /// True when a UI-thread live-brush composition reused the last valid cached animation
    /// frame from `DynamicSplitCache` instead of blocking on animated-media recomposition;
    /// the caller should schedule an async dynamic tile job to warm the new animation frame.
    pub used_stale_anim_cache: bool,
    /// True when a UI-thread live-brush composition encountered a cold `DynamicSplitCache`
    /// on a tile requiring split-band isolation (higher layers, non-unit opacity, erase with
    /// lower layers, peer previews, or non-Normal blend modes) and returned a fast non-blocking
    /// preview while `WarmSplitBands` populates the exact `[f32; 4]` bands off-thread.
    pub used_cold_split_fallback: bool,
    /// True when a UI-thread live-brush composition did not yet have an exact valid committed
    /// base tile for the current `edit_seq` and composited onto a non-white provisional fallback
    /// while the static tile finishes rasterizing off-thread.
    pub used_stale_base: bool,
}

#[derive(Clone)]
enum PlanItem {
    DirectStroke(StrokeId),
    DirectMedia(MediaId),
    DirectPatch(PatchId),
    Summary(SummaryKey, SummaryEpoch),
    PreviewStroke(usize),
}

#[derive(Default)]
struct LayerPlan {
    items: Vec<(ChronologicalKey, PlanItem)>,
    has_preview: bool,
    has_live_blend: bool,
    earliest_anim_rev: Option<u64>,
}

struct TilePlan {
    layers: [LayerPlan; LAYER_COUNT],
    /// Visible, non-empty layer indices ordered bottom-to-top per `world.layer_order`.
    active_order: Vec<u8>,
}

impl TilePlan {
    fn has_any_dynamic(&self) -> bool {
        self.active_order.iter().any(|&l| {
            let lp = &self.layers[usize::from(l)];
            lp.has_preview || lp.has_live_blend || lp.earliest_anim_rev.is_some()
        })
    }

    fn count_distinct_devices(&self) -> usize {
        let mut devs = BTreeSet::new();
        let mut has_summary = false;
        for &l in &self.active_order {
            for (ckey, _) in &self.layers[usize::from(l)].items {
                if let Some(d) = ckey.device {
                    devs.insert(d);
                } else {
                    has_summary = true;
                }
            }
        }
        devs.len().max(usize::from(has_summary))
    }
}
/// Optional dynamic overlay and visibility inputs for composing one `260×260` tile.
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
    for &layer_id in &plan.active_order {
        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok((Vec::new(), pending_assets));
        }
        scratch.fill([0.0; 4]);
        let lp = &plan.layers[usize::from(layer_id)];
        let ok = run_plan_items(&tile_params, &lp.items, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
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

/// Directly compose one `260×260` world tile across all 8 layers in `world.layer_order`.
/// Uses `DynamicSplitCache` automatically when any layer has live/peer previews, live blend,
/// or animated `SharedMedia`, with clean single-pass fallback if cache is full.
pub fn compose_world_tile(
    params: &TileComposeParams<'_>,
    split_cache: Option<&mut DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Direct), false, resolve_media)
}

/// Thread-safe counterpart of `compose_world_tile` sharing a `Mutex<DynamicSplitCache>`
/// across parallel dynamic-tile workers (acquires the lock only for brief `get`/`insert`).
pub fn compose_world_tile_shared(
    params: &TileComposeParams<'_>,
    split_cache: Option<&std::sync::Mutex<DynamicSplitCache>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Shared), false, resolve_media)
}

/// UI-thread live-brush composition helper: reuses the last valid cached animated-media
/// band from `DynamicSplitCache` when an animation tick misses so animated-media recomposition
/// stays off the UI thread even while actively drawing over animated media.
pub(crate) fn compose_world_tile_shared_prefer_cached_anim(
    params: &TileComposeParams<'_>,
    split_cache: Option<&std::sync::Mutex<DynamicSplitCache>>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_inner(params, split_cache.map(SplitCacheRef::Shared), true, resolve_media)
}

fn determine_focus_layer(params: &TileComposeParams<'_>, plan: &TilePlan) -> Option<u8> {
    if let Some(live) = params.live_blend
        && usize::from(live.layer) < LAYER_COUNT
        && plan.active_order.contains(&live.layer)
    {
        return Some(live.layer);
    }
    if let Some((sid, _)) = params.live_brush
        && let Some(p) = params.previews.iter().find(|p| p.visible && p.stroke.id == sid)
        && plan.active_order.contains(&p.stroke.layer)
    {
        return Some(p.stroke.layer);
    }
    for &l in plan.active_order.iter().rev() {
        if plan.layers[usize::from(l)].has_preview {
            return Some(l);
        }
    }
    plan.active_order.iter().rev().find(|&&l| plan.layers[usize::from(l)].earliest_anim_rev.is_some()).copied()
}

fn compose_world_tile_inner(
    params: &TileComposeParams<'_>,
    split_cache: Option<SplitCacheRef<'_>>,
    prefer_cached_anim: bool,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    compose_world_tile_with_focus(params, split_cache, prefer_cached_anim, None, resolve_media)
}

fn compose_world_tile_with_focus(
    params: &TileComposeParams<'_>,
    mut split_cache: Option<SplitCacheRef<'_>>,
    prefer_cached_anim: bool,
    focus_override: Option<u8>,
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
            used_stale_anim_cache: false,
            used_cold_split_fallback: false,
            used_stale_base: false,
        });
    }

    let device_layers = plan.count_distinct_devices();
    let any_dynamic = plan.has_any_dynamic();
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let mut used_stale_anim_cache = false;

    let output = if !any_dynamic || split_cache.is_none() {
        let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
        let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
        let world = params.index.world();
        for &layer_id in &plan.active_order {
            if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Ok(cancelled_result());
            }
            scratch.fill([0.0; 4]);
            let lp = &plan.layers[usize::from(layer_id)];
            let ok = run_plan_items(params, &lp.items, &mut scratch, &mut pending_assets, &mut rendered_objects, &mut brush_work, resolve_media)?;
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
        output
    } else if let Some(cache) = split_cache.as_mut() {
        let focus = focus_override.or_else(|| determine_focus_layer(params, &plan));
        let out = compose_layers_with_split_cache(
            params,
            &plan,
            focus,
            cache,
            prefer_cached_anim,
            &mut used_stale_anim_cache,
            &mut pending_assets,
            &mut rendered_objects,
            &mut brush_work,
            resolve_media,
        )?;
        if out.is_empty() {
            return Ok(cancelled_result());
        }
        out
    } else {
        vec![[1.0f32; 4]; TILE_PIXELS]
    };

    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(cancelled_result());
    }
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews, params.live_blend.is_some());
    let rgba8 = pack_world_tile_rgba8(params.tile, &output, all_aliased);
    Ok(TileComposeResult {
        rgba8,
        pending_assets,
        device_layers,
        rendered_objects,
        cancelled: false,
        used_stale_anim_cache,
        used_cold_split_fallback: false,
        used_stale_base: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn compose_layers_with_split_cache(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    focus_layer: Option<u8>,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(Vec::new());
    }
    let world = params.index.world();
    let Some(focus) = focus_layer.filter(|&l| usize::from(l) < LAYER_COUNT) else {
        let mut output = vec![[1.0f32; 4]; TILE_PIXELS];
        for &layer_id in &plan.active_order {
            let buf = compose_single_layer_with_splits(
                params,
                layer_id,
                &plan.layers[usize::from(layer_id)],
                cache,
                prefer_cached_anim,
                used_stale_anim_cache,
                pending_assets,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if buf.is_empty() {
                return Ok(Vec::new());
            }
            let (mode, op) = world.layers.get(usize::from(layer_id)).map_or((LayerBlendMode::Normal, 1.0), |l| (l.blend_mode, l.opacity));
            blend_layer_over(&mut output, &buf, mode, op);
        }
        return Ok(output);
    };

    let (below_layers, above_layers) = split_order_around(&plan.active_order, &world.layer_order, focus);

    // 1. Below-L band (composited onto white paper [1.0; 4]).
    let mut output = compose_layer_group_band(
        params,
        plan,
        b"below-band-v2:",
        &below_layers,
        true,
        cache,
        prefer_cached_anim,
        used_stale_anim_cache,
        pending_assets,
        rendered_objects,
        brush_work,
        resolve_media,
    )?;
    if output.is_empty() {
        return Ok(Vec::new());
    }

    // 2. Above-L band: build and cache BEFORE Focus Layer L so rapid commits on Focus Layer L
    // reuse invariant above/below bands even if focus work cancels.
    // Non-Normal blend modes in `above_layers` are non-associative over an empty transparent band,
    // so only collapse `above_layers` into `above-band-v2:` when every above layer is `Normal`.
    let above_all_normal = above_layers.iter().all(|&l| world.layers.get(usize::from(l)).is_none_or(|layer| layer.blend_mode.is_normal()));
    let above_collapsed = if !above_layers.is_empty() && above_all_normal {
        let buf = compose_layer_group_band(
            params,
            plan,
            b"above-band-v2:",
            &above_layers,
            false,
            cache,
            prefer_cached_anim,
            used_stale_anim_cache,
            pending_assets,
            rendered_objects,
            brush_work,
            resolve_media,
        )?;
        if buf.is_empty() {
            return Ok(Vec::new());
        }
        Some(buf)
    } else {
        None
    };
    let mut above_individual: Vec<(u8, Vec<[f32; 4]>)> = Vec::new();
    if !above_layers.is_empty() && !above_all_normal {
        above_individual.reserve(above_layers.len());
        for &l in &above_layers {
            let lbuf = compose_single_layer_with_splits(
                params,
                l,
                &plan.layers[usize::from(l)],
                cache,
                prefer_cached_anim,
                used_stale_anim_cache,
                pending_assets,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if lbuf.is_empty() {
                return Ok(Vec::new());
            }
            above_individual.push((l, lbuf));
        }
    }

    // 3. Focus Layer L (cached committed prefix + live previews + live blend).
    if plan.active_order.contains(&focus) {
        let focus_buf = compose_single_layer_with_splits(
            params,
            focus,
            &plan.layers[usize::from(focus)],
            cache,
            prefer_cached_anim,
            used_stale_anim_cache,
            pending_assets,
            rendered_objects,
            brush_work,
            resolve_media,
        )?;
        if focus_buf.is_empty() {
            return Ok(Vec::new());
        }
        let (mode, op) = world.layers.get(usize::from(focus)).map_or((LayerBlendMode::Normal, 1.0), |l| (l.blend_mode, l.opacity));
        blend_layer_over(&mut output, &focus_buf, mode, op);
    }

    // 4. Composite Above-L layers on top: collapsed associative fast path when all Normal,
    // or exact bottom-to-top per-layer `blend_layer_over` when any above layer is non-Normal.
    if let Some(above_buf) = above_collapsed {
        src_over_layer(&mut output, &above_buf);
    } else {
        for (l, lbuf) in &above_individual {
            let (mode, op) = world.layers.get(usize::from(*l)).map_or((LayerBlendMode::Normal, 1.0), |layer| (layer.blend_mode, layer.opacity));
            blend_layer_over(&mut output, lbuf, mode, op);
        }
    }

    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn compose_layer_group_band(
    params: &TileComposeParams<'_>,
    plan: &TilePlan,
    band_tag: &[u8],
    layers: &[u8],
    opaque_white_base: bool,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    let base_color = if opaque_white_base { [1.0f32; 4] } else { [0.0f32; 4] };
    if layers.is_empty() {
        return Ok(vec![base_color; TILE_PIXELS]);
    }
    let world = params.index.world();
    let has_any_preview = layers.iter().any(|&l| plan.layers[usize::from(l)].has_preview);
    if has_any_preview {
        // Rare case: a peer is actively previewing on another layer simultaneously.
        let mut buf = vec![base_color; TILE_PIXELS];
        for &l in layers {
            let lbuf = compose_single_layer_with_splits(
                params,
                l,
                &plan.layers[usize::from(l)],
                cache,
                prefer_cached_anim,
                used_stale_anim_cache,
                pending_assets,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if lbuf.is_empty() {
                return Ok(Vec::new());
            }
            let (mode, op) = world.layers.get(usize::from(l)).map_or((LayerBlendMode::Normal, 1.0), |layer| (layer.blend_mode, layer.opacity));
            blend_layer_over(&mut buf, &lbuf, mode, op);
        }
        return Ok(buf);
    }

    let has_anim = layers.iter().any(|&l| plan.layers[usize::from(l)].earliest_anim_rev.is_some());
    let static_sig = hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, None);
    let band_key = if has_anim {
        SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_group(params.index, band_tag, params.hidden_layers, plan, layers, Some(params.elapsed_ms)),
        }
    } else {
        SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: static_sig }
    };

    if let Some(hit) = cache.get(&band_key) {
        return Ok((*hit).clone());
    }
    if has_anim
        && prefer_cached_anim
        && let Some(stale) = cache.get_latest_anim(params.scope_gen, params.tile, static_sig)
    {
        *used_stale_anim_cache = true;
        return Ok((*stale).clone());
    }

    let mut band = vec![base_color; TILE_PIXELS];
    let mut scratch = vec![[0.0f32; 4]; TILE_PIXELS];
    let mut band_pending = BTreeSet::new();
    for &l in layers {
        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(Vec::new());
        }
        scratch.fill([0.0; 4]);
        let lp = &plan.layers[usize::from(l)];
        let ok = run_plan_items(params, &lp.items, &mut scratch, &mut band_pending, rendered_objects, brush_work, resolve_media)?;
        if !ok {
            return Ok(Vec::new());
        }
        let (mode, op) = world.layers.get(usize::from(l)).map_or((LayerBlendMode::Normal, 1.0), |layer| (layer.blend_mode, layer.opacity));
        blend_layer_over(&mut band, &scratch, mode, op);
    }
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(Vec::new());
    }
    if band_pending.is_empty() {
        if has_anim {
            cache.insert_anim_accepted(static_sig, band_key, Arc::new(band.clone()));
        } else {
            cache.insert(band_key, Arc::new(band.clone()));
        }
    } else {
        pending_assets.extend(band_pending);
    }
    Ok(band)
}

fn cancelled_result() -> TileComposeResult {
    TileComposeResult {
        rgba8: Vec::new(),
        pending_assets: BTreeSet::new(),
        device_layers: 0,
        rendered_objects: 0,
        cancelled: true,
        used_stale_anim_cache: false,
        used_cold_split_fallback: false,
        used_stale_base: false,
    }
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
        match obj {
            SceneObject::Stroke(id) => {
                layers[l].items.push((ChronologicalKey::stroke(entry.created_rev, entry.device, id), PlanItem::DirectStroke(id)));
                direct_revs[l].push((entry.created_rev, entry.rect));
            }
            SceneObject::Media(id) => {
                if let Some(m) = world.media.get(&id)
                    && m.media.frames.len() > 1
                {
                    layers[l].earliest_anim_rev = Some(layers[l].earliest_anim_rev.map_or(entry.created_rev, |prev| prev.min(entry.created_rev)));
                }
                layers[l].items.push((ChronologicalKey::media(entry.created_rev, entry.device, id), PlanItem::DirectMedia(id)));
                direct_revs[l].push((entry.created_rev, entry.rect));
            }
            SceneObject::Patch(id) => {
                layers[l].items.push((ChronologicalKey::patch(entry.created_rev, entry.device, id), PlanItem::DirectPatch(id)));
                direct_revs[l].push((entry.created_rev, entry.rect));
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
        for &(rev, drect) in &direct_revs[l] {
            if rev > epoch.min_rev && rev < epoch.max_rev && drect.intersects(&srect) {
                splits.push(rev);
            }
        }
        if splits.is_empty() {
            layers[l].items.push((ChronologicalKey::summary(epoch.min_rev, *skey), PlanItem::Summary(*skey, epoch.clone())));
        } else {
            splits.sort_unstable();
            splits.dedup();
            for sub_epoch in index.split_summary_epochs_for_layer(*skey, epoch.layer, &splits) {
                layers[l].items.push((ChronologicalKey::summary(sub_epoch.min_rev, *skey), PlanItem::Summary(*skey, sub_epoch)));
            }
        }
    }

    let preview_base_rev = world
        .revision
        .max(world.strokes.values().map(|s| s.created_revision).max().unwrap_or(0))
        .max(world.media.values().map(|m| m.created_revision).max().unwrap_or(0))
        .max(world.patches.values().map(|p| p.created_revision).max().unwrap_or(0))
        .saturating_add(1);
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
        layers[l].has_preview = true;
        let rev = preview_base_rev.max(shared.created_revision);
        layers[l].items.push((ChronologicalKey::preview(rev, shared.device, shared.stroke.id), PlanItem::PreviewStroke(pidx)));
    }

    if let Some(live) = params.live_blend {
        let l = usize::from(live.layer);
        if l < LAYER_COUNT && (visible_mask & (1u8 << l)) != 0 && live.world_rect.intersects(&tile_rect) {
            layers[l].has_live_blend = true;
        }
    }

    let mut active_order = Vec::with_capacity(LAYER_COUNT);
    for &layer_id in &world.layer_order {
        let l = usize::from(layer_id);
        if l >= LAYER_COUNT || (visible_mask & (1u8 << l)) == 0 {
            continue;
        }
        if !layers[l].items.is_empty() || layers[l].has_live_blend {
            layers[l].items.sort_by_key(|(k, _)| *k);
            active_order.push(layer_id);
        }
    }

    Ok(TilePlan { layers, active_order })
}

#[allow(clippy::too_many_arguments)]
fn compose_single_layer_with_splits(
    params: &TileComposeParams<'_>,
    layer_id: u8,
    lp: &LayerPlan,
    cache: &mut SplitCacheRef<'_>,
    prefer_cached_anim: bool,
    used_stale_anim_cache: &mut bool,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<Vec<[f32; 4]>> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(Vec::new());
    }
    let accepted_end = lp.items.partition_point(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    let accepted_items = lp.items.get(..accepted_end).unwrap_or_default();
    let preview_items = lp.items.get(accepted_end..).unwrap_or_default();

    let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
    let static_sig = if lp.earliest_anim_rev.is_some() && !accepted_items.is_empty() {
        Some(hash_layer_accepted_static_sig(params.index, layer_id, accepted_items))
    } else {
        None
    };
    let anim_accepted_key = if lp.earliest_anim_rev.is_some() && !accepted_items.is_empty() {
        Some(SplitBandKey {
            scope_gen: params.scope_gen,
            tile: params.tile,
            band_hash: hash_layer_accepted_anim(params.index, layer_id, accepted_items, params.elapsed_ms),
        })
    } else {
        None
    };

    if let Some(ref key) = anim_accepted_key
        && let Some(hit) = cache.get(key)
    {
        layer.copy_from_slice(&hit);
    } else if prefer_cached_anim
        && let Some(sig) = static_sig
        && let Some(stale_hit) = cache.get_latest_anim(params.scope_gen, params.tile, sig)
    {
        layer.copy_from_slice(&stale_hit);
        *used_stale_anim_cache = true;
    } else if !accepted_items.is_empty() {
        let first_dyn = accepted_items.iter().position(|(_, item)| is_dynamic_accepted(params.index, item)).unwrap_or(accepted_items.len());
        let prefix_items = accepted_items.get(..first_dyn).unwrap_or_default();
        let suffix_items = accepted_items.get(first_dyn..).unwrap_or_default();
        let mut accepted_pending = BTreeSet::new();

        if !prefix_items.is_empty() {
            let key0 =
                SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_layer_static_run(params.index, layer_id, 0, prefix_items) };
            if let Some(hit) = cache.get(&key0) {
                layer.copy_from_slice(&hit);
            } else {
                let mut pref_pending = BTreeSet::new();
                let ok = run_plan_items(params, prefix_items, &mut layer, &mut pref_pending, rendered_objects, brush_work, resolve_media)?;
                if !ok || params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Ok(Vec::new());
                }
                if pref_pending.is_empty() {
                    cache.insert(key0, Arc::new(layer.clone()));
                } else {
                    accepted_pending.extend(pref_pending);
                }
            }
        }

        if !suffix_items.is_empty() {
            let ok = run_suffix_with_associative_cache(
                params,
                layer_id,
                suffix_items,
                &mut layer,
                cache,
                &mut accepted_pending,
                rendered_objects,
                brush_work,
                resolve_media,
            )?;
            if !ok {
                return Ok(Vec::new());
            }
        }

        if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(Vec::new());
        }
        if let (Some(key), Some(sig)) = (anim_accepted_key, static_sig) {
            if accepted_pending.is_empty() {
                cache.insert_anim_accepted(sig, key, Arc::new(layer.clone()));
            } else {
                pending_assets.extend(accepted_pending);
            }
        } else {
            pending_assets.extend(accepted_pending);
        }
    }

    if !preview_items.is_empty() {
        let ok = run_plan_items(params, preview_items, &mut layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
        if !ok {
            return Ok(Vec::new());
        }
    }
    if let Some(live) = params.live_blend
        && live.layer == layer_id
    {
        let live_preserve_alpha = params.index.world().layers.get(usize::from(layer_id)).is_some_and(|l| l.lock_alpha);
        composite_live_blend_in_tile(&live, params.tile, &mut layer, live_preserve_alpha);
        *rendered_objects = rendered_objects.saturating_add(1);
    }
    Ok(layer)
}

fn is_dynamic_accepted(index: &WorldSceneIndex, item: &PlanItem) -> bool {
    matches!(item, PlanItem::DirectMedia(id) if index.world().media.get(id).is_some_and(|m| m.media.frames.len() > 1))
}

fn is_static_src_over(index: &WorldSceneIndex, item: &PlanItem) -> bool {
    match item {
        PlanItem::DirectStroke(id) => index.world().strokes.get(id).is_some_and(|s| {
            !s.stroke.erase
                && !s.stroke.preserve_alpha
                && s.stroke.brush.as_deref().is_none_or(|b| !b.behind && matches!(b.mode, photocraft_scene::brush::BrushBlendMode::Normal))
        }),
        PlanItem::DirectMedia(id) => index.world().media.get(id).is_some_and(|m| !m.media.preserve_alpha && m.media.frames.len() <= 1),
        PlanItem::DirectPatch(id) => index.world().patches.get(id).is_some_and(|p| !p.patch.preserve_alpha && matches!(p.patch.kind, PatchKind::Fill { .. })),
        PlanItem::Summary(..) => true,
        PlanItem::PreviewStroke(_) => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_suffix_with_associative_cache(
    params: &TileComposeParams<'_>,
    layer_id: u8,
    suffix_items: &[(ChronologicalKey, PlanItem)],
    layer: &mut [[f32; 4]],
    cache: &mut SplitCacheRef<'_>,
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    const MIN_CACHEABLE_RUN: usize = 8;
    let mut pos = 0usize;
    let mut band_idx = 1u32;
    while pos < suffix_items.len() {
        if is_static_src_over(params.index, &suffix_items[pos].1) {
            let start = pos;
            while pos < suffix_items.len() && is_static_src_over(params.index, &suffix_items[pos].1) {
                pos += 1;
            }
            let slice = suffix_items.get(start..pos).unwrap_or_default();
            if slice.len() >= MIN_CACHEABLE_RUN {
                let key =
                    SplitBandKey { scope_gen: params.scope_gen, tile: params.tile, band_hash: hash_layer_static_run(params.index, layer_id, band_idx, slice) };
                if let Some(hit) = cache.get(&key) {
                    src_over_layer(layer, &hit);
                } else {
                    let mut band = vec![[0.0f32; 4]; TILE_PIXELS];
                    let mut run_pending = BTreeSet::new();
                    let ok = run_plan_items(params, slice, &mut band, &mut run_pending, rendered_objects, brush_work, resolve_media)?;
                    if !ok || params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Ok(false);
                    }
                    src_over_layer(layer, &band);
                    if run_pending.is_empty() {
                        cache.insert(key, Arc::new(band));
                    } else {
                        pending_assets.extend(run_pending);
                    }
                }
                band_idx = band_idx.saturating_add(1);
                continue;
            }
            let ok = run_plan_items(params, slice, layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(false);
            }
        } else {
            let slice = suffix_items.get(pos..pos + 1).unwrap_or_default();
            let ok = run_plan_items(params, slice, layer, pending_assets, rendered_objects, brush_work, resolve_media)?;
            if !ok {
                return Ok(false);
            }
            pos += 1;
        }
    }
    Ok(true)
}
