use super::super::index::{SceneObject, TileQuery, WorldSceneIndex};
use super::render::{composite_live_blend_onto_rgba8, compute_legacy_stroke_coverage, dither_noise, rasterize_legacy_stroke_in_tile, src_over_layer};
use super::split_cache::{DynamicSplitCache, SplitCacheRef, take_warm_split_snapshot};
use super::{
    BAND_BYTES, PlanItem, RgbaFrame, SIDE, TILE_PIXELS, TileComposeParams, TileComposeResult, build_layered_plan, compose_layers_with_split_cache,
    compose_world_tile_inner, compose_world_tile_with_focus,
};
use crate::Result;
use crate::world_brush::{
    MAX_BRUSH_WORK_SAMPLES, RasterizedBrushStroke, WORLD_BRUSH_TILE, composite_brush_onto_rgba8_tile, pack_world_tile_rgba8, rasterize_world_stroke_in_tile,
};
use photocraft_scene::shared::SharedStroke;
use photocraft_scene::shared::media::MediaFrame;
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey};
use photocraft_scene::{LAYER_COUNT, Stroke, StrokeId};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Cached committed RGBA8 tile passed into non-blocking UI-thread live-brush composition so
/// cold tiles never block the UI thread rasterizing thousands of committed strokes.
#[derive(Clone, Copy)]
pub struct LiveColdBase<'a> {
    pub rgba8: Option<&'a [u8]>,
    pub is_exact_anim: bool,
    pub is_exact_static: bool,
}

/// UI-thread non-blocking live-brush and live-blend composition:
/// - Fast path A: associative `SrcOver` (`Normal`/`Dissolve`, non-`Behind`) or `erase: true`
///   with no visible layers above active layer `L`, `layers[L].opacity == 1.0`, no visible layers
///   below `L` when erasing, no `live_blend`, and no other peer previews composites directly onto
///   `base.rgba8` in `~0.1 ms` without touching `DynamicSplitCache`.
/// - Fast path B: when Below-L, Layer-L prefix, and Above-L bands in `DynamicSplitCache` are warm,
///   runs bit-exact `[f32; 4]` 8-layer composition in `~0.5–1.5 ms`.
/// - Cold path C: never rasterizes committed static bands on the UI thread; returns an immediate
///   non-blocking preview (`used_cold_split_fallback = true`, compositing `live_blend` or the
///   live brush directly onto `base.rgba8`) while `WarmSplitBands` populates the exact Below-L /
///   Layer-L / Above-L `[f32; 4]` bands off-thread.
pub(crate) fn compose_world_tile_nonblocking_live(
    params: &TileComposeParams<'_>,
    local_stroke_id: StrokeId,
    base: LiveColdBase<'_>,
    split_cache: &std::sync::Mutex<DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<TileComposeResult> {
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(params, &query, tile_rect, true)?;
    let device_layers = plan.count_distinct_devices();
    let any_committed =
        plan.active_order.iter().any(|&l| plan.layers[usize::from(l)].items.iter().any(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_))));
    let base_is_exact_static = base.is_exact_static || (!any_committed && base.rgba8.is_none());
    let world = params.index.world();

    if let Some(live) = params.live_blend {
        let live_hidden = usize::from(live.layer) >= LAYER_COUNT
            || (params.hidden_layers & (1u8 << live.layer)) != 0
            || world.layers.get(usize::from(live.layer)).is_none_or(|l| l.opacity <= 0.0);
        if live_hidden || !live.world_rect.intersects(&tile_rect) {
            let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
            return Ok(TileComposeResult {
                rgba8,
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
        let focus = Some(live.layer);
        let (cache_disabled, snapshot) = {
            let mut guard = split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let disabled = guard.max_bytes() < BAND_BYTES;
            let snap = if disabled {
                None
            } else if !any_committed {
                Some(DynamicSplitCache::new(usize::MAX))
            } else {
                take_warm_split_snapshot(params, &plan, focus, &mut guard)
            };
            (disabled, snap)
        };
        if let Some(mut snap) = snapshot {
            return compose_world_tile_with_focus(params, Some(SplitCacheRef::Direct(&mut snap)), true, focus, resolve_media);
        }
        if cache_disabled {
            return compose_world_tile_inner(params, Some(SplitCacheRef::Shared(split_cache)), true, resolve_media);
        }
        let live_layer_meta = world.layers.get(usize::from(live.layer));
        if live_layer_meta.is_some_and(|l| !l.blend_mode.is_normal() || l.lock_alpha) {
            let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
            return Ok(TileComposeResult {
                rgba8,
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: true,
                used_stale_base: !base_is_exact_static,
            });
        }
        let base_bytes = base.rgba8.unwrap_or(&[]);
        let rgba8 = composite_live_blend_onto_rgba8(&live, params.tile, base_bytes);
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 1,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: true,
            used_stale_base: !base_is_exact_static,
        });
    }

    let Some(local_shared) = params.previews.iter().find(|p| p.visible && p.stroke.id == local_stroke_id) else {
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    };

    let local_layer = local_shared.stroke.layer;
    let local_hidden = usize::from(local_layer) >= LAYER_COUNT
        || (params.hidden_layers & (1u8 << local_layer)) != 0
        || world.layers.get(usize::from(local_layer)).is_none_or(|l| l.opacity <= 0.0);
    if local_hidden {
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    }

    let has_other_previews = plan.active_order.iter().any(|&l| {
        plan.layers[usize::from(l)]
            .items
            .iter()
            .any(|(_, item)| matches!(item, PlanItem::PreviewStroke(pidx) if params.previews.get(*pidx).is_some_and(|p| p.stroke.id != local_stroke_id)))
    });
    let focus_pos = plan.active_order.iter().position(|&l| l == local_layer);
    let has_layers_above = focus_pos.is_some_and(|pos| pos + 1 < plan.active_order.len());
    let has_layers_below = focus_pos.is_some_and(|pos| pos > 0);
    let local_layer_meta = world.layers.get(usize::from(local_layer));
    let local_opacity = local_layer_meta.map_or(1.0, |l| l.opacity);
    let local_normal_blend = local_layer_meta.is_none_or(|l| l.blend_mode.is_normal());
    let unit_opacity = (local_opacity - 1.0).abs() <= 1e-6;
    let stroke_is_fast_op =
        local_shared.stroke.erase
            || local_shared.stroke.brush.as_deref().is_none_or(|b| {
                !b.behind && matches!(b.mode, photocraft_scene::brush::BrushBlendMode::Normal | photocraft_scene::brush::BrushBlendMode::Dissolve)
            });
    let is_fast_path_a = stroke_is_fast_op
        && local_normal_blend
        && !local_shared.stroke.preserve_alpha
        && !has_other_previews
        && !has_layers_above
        && unit_opacity
        && (!local_shared.stroke.erase || !has_layers_below);
    let all_aliased = is_tile_all_aliased(params.index, &query, params.previews, params.live_blend.is_some());

    // Exact no-op erase or preserve_alpha paint when active layer has no committed content and no other previews.
    let local_has_committed = plan.layers[usize::from(local_layer)].items.iter().any(|(_, item)| !matches!(item, PlanItem::PreviewStroke(_)));
    if (local_shared.stroke.erase || local_shared.stroke.preserve_alpha) && !local_has_committed && !has_other_previews {
        if base.is_exact_static
            && let Some(base_bytes) = base.rgba8
        {
            return Ok(TileComposeResult {
                rgba8: base_bytes.to_vec(),
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
        if !any_committed && base.rgba8.is_none() {
            return Ok(TileComposeResult {
                rgba8: vec![255u8; TILE_PIXELS * 4],
                pending_assets: BTreeSet::new(),
                device_layers,
                rendered_objects: 0,
                cancelled: false,
                used_stale_anim_cache: !base.is_exact_anim,
                used_cold_split_fallback: false,
                used_stale_base: !base_is_exact_static,
            });
        }
    }

    if is_fast_path_a {
        let base_bytes = base.rgba8.unwrap_or(&[]);
        let rgba8 = if local_shared.stroke.erase {
            composite_live_erase_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
        } else {
            composite_live_stroke_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
        };
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 1,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: false,
            used_stale_base: !base_is_exact_static,
        });
    }

    // Atomically probe, LRU-refresh, and snapshot Below-L, Layer-L prefix, and Above-L bands
    // under a single mutex acquisition to eliminate the TOCTOU eviction race on the UI thread.
    let focus = Some(local_layer);
    let (cache_disabled, snapshot) = {
        let mut guard = split_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let disabled = guard.max_bytes() < BAND_BYTES;
        let snap = if disabled {
            None
        } else if !any_committed {
            Some(DynamicSplitCache::new(usize::MAX))
        } else {
            take_warm_split_snapshot(params, &plan, focus, &mut guard)
        };
        (disabled, snap)
    };
    if let Some(mut snap) = snapshot {
        return compose_world_tile_with_focus(params, Some(SplitCacheRef::Direct(&mut snap)), true, focus, resolve_media);
    }
    if cache_disabled {
        return compose_world_tile_inner(params, Some(SplitCacheRef::Shared(split_cache)), true, resolve_media);
    }

    // Cold tile requiring split-band isolation: never block UI thread rasterizing committed bands.
    // Hold `base.rgba8` until `WarmSplitBands` finishes whenever compositing onto flattened opaque
    // `base.rgba8` would produce an inaccurate flash (erasing over lower layers, `preserve_alpha`
    // needing Layer L's alpha mask, or a non-Normal layer blend mode).
    if (local_shared.stroke.erase && has_layers_below) || local_shared.stroke.preserve_alpha || !local_normal_blend {
        let rgba8 = base.rgba8.map_or_else(|| vec![255u8; TILE_PIXELS * 4], |b| b.to_vec());
        return Ok(TileComposeResult {
            rgba8,
            pending_assets: BTreeSet::new(),
            device_layers,
            rendered_objects: 0,
            cancelled: false,
            used_stale_anim_cache: !base.is_exact_anim,
            used_cold_split_fallback: true,
            used_stale_base: !base_is_exact_static,
        });
    }
    let base_bytes = base.rgba8.unwrap_or(&[]);
    let rgba8 = if local_shared.stroke.erase {
        composite_live_erase_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
    } else {
        composite_live_stroke_onto_rgba8(params.tile, &local_shared.stroke, params.live_brush, base_bytes, all_aliased)?
    };
    Ok(TileComposeResult {
        rgba8,
        pending_assets: BTreeSet::new(),
        device_layers,
        rendered_objects: 1,
        cancelled: false,
        used_stale_anim_cache: !base.is_exact_anim,
        used_cold_split_fallback: true,
        used_stale_base: !base_is_exact_static,
    })
}

/// Populate `DynamicSplitCache` (Below-L, Layer-L prefix, Above-L) off-thread so live drawing
/// or blending on `active_layer` hits warm split bands immediately.
pub(crate) fn warm_dynamic_split_bands(
    params: &TileComposeParams<'_>,
    active_layer: u8,
    split_cache: &std::sync::Mutex<DynamicSplitCache>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(false);
    }
    let query = params.index.query_tile(params.tile);
    let tile_rect = params.tile.physical_rect();
    let plan = build_layered_plan(params, &query, tile_rect, true)?;
    if plan.active_order.is_empty() {
        return Ok(true);
    }
    let mut cache_ref = SplitCacheRef::Shared(split_cache);
    let mut used_stale = false;
    let mut pending_assets = BTreeSet::new();
    let mut rendered_objects = 0usize;
    let mut brush_work = 0u64;
    let out = compose_layers_with_split_cache(
        params,
        &plan,
        Some(active_layer),
        &mut cache_ref,
        false,
        &mut used_stale,
        &mut pending_assets,
        &mut rendered_objects,
        &mut brush_work,
        resolve_media,
    )?;
    Ok(!out.is_empty() && !params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)))
}

fn composite_live_erase_onto_rgba8(
    tile: TileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Result<Vec<u8>> {
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] };
    let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let erase_px = |px: usize, py: usize, e: f32, out: &mut [u8]| {
        if px >= SIDE || py >= SIDE || e <= 0.0 {
            return;
        }
        let e = e.clamp(0.0, 1.0);
        let inv = 1.0 - e;
        let off = (py * SIDE + px) * 4;
        let Some(slot) = out.get_mut(off..off + 4) else { return };
        let dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(slot[3]) / 255.0];
        let d = if all_aliased {
            0.0
        } else {
            let wx = base_wx.wrapping_add(px as i128);
            let wy = base_wy.wrapping_add(py as i128);
            (dither_noise(wx, wy, tile.lod) - 0.5) / 255.0
        };
        let a = (((dst[3] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[0] = ((((dst[0] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[1] = ((((dst[1] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[2] = ((((dst[2] * inv + e) + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[3] = a;
    };

    if stroke.brush.is_some() {
        let owned;
        let raster = if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            live_raster
        } else {
            let mut work = 0u64;
            let Some(r) = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? else {
                return Ok(out);
            };
            owned = r;
            &owned
        };
        let stride = WORLD_BRUSH_TILE as usize;
        let direct_premul = raster.is_direct_premul();
        for bt in &raster.tiles {
            if let Some((src, k)) = bt.uniform_pixel {
                let e = if direct_premul { src[3] } else { k * src[3] };
                if e <= 0.0 {
                    continue;
                }
                for ly in 0..bt.height as usize {
                    let py = bt.y0 as usize + ly;
                    for lx in 0..bt.width as usize {
                        erase_px(bt.x0 as usize + lx, py, e, &mut out);
                    }
                }
                continue;
            }
            for ly in 0..bt.height as usize {
                let py = bt.y0 as usize + ly;
                for lx in 0..bt.width as usize {
                    let ti = ly * stride + lx;
                    let e = if direct_premul {
                        bt.pixels.get(ti).map_or(0.0, |s| s[3])
                    } else {
                        let k = bt.mask.get(ti).copied().unwrap_or(0.0);
                        let sa = bt.pixels.get(ti).map_or(0.0, |s| s[3]);
                        k * sa
                    };
                    if e > 0.0 {
                        erase_px(bt.x0 as usize + lx, py, e, &mut out);
                    }
                }
            }
        }
        return Ok(out);
    }

    if let Some(cov) = compute_legacy_stroke_coverage(stroke, tile)? {
        for py in 0..SIDE {
            let row = py * SIDE;
            for px in 0..SIDE {
                let c = cov.get(row + px).copied().unwrap_or(0.0);
                if c > 0.0 {
                    erase_px(px, py, c, &mut out);
                }
            }
        }
    }
    Ok(out)
}

fn composite_live_stroke_onto_rgba8(
    tile: TileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Result<Vec<u8>> {
    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            return Ok(composite_brush_onto_rgba8_tile(tile, live_raster, base_rgba8, all_aliased));
        }
        let mut work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? {
            return Ok(composite_brush_onto_rgba8_tile(tile, &raster, base_rgba8, all_aliased));
        }
        return Ok(if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] });
    }
    let mut layer = vec![[0.0f32; 4]; TILE_PIXELS];
    if !rasterize_legacy_stroke_in_tile(stroke, tile, &mut layer)? {
        return Ok(if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] });
    }
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 {
        base_rgba8
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| [f32::from(c[0]) / 255.0, f32::from(c[1]) / 255.0, f32::from(c[2]) / 255.0, f32::from(c[3]) / 255.0])
            .collect::<Vec<_>>()
    } else {
        vec![[1.0f32; 4]; TILE_PIXELS]
    };
    src_over_layer(&mut out, &layer);
    Ok(pack_world_tile_rgba8(tile, &out, all_aliased))
}
pub(super) fn is_tile_all_aliased(index: &WorldSceneIndex, query: &TileQuery, previews: &[SharedStroke], has_live_blend: bool) -> bool {
    if has_live_blend {
        return false;
    }
    let mut has_any_brush = false;
    for &obj in &query.direct {
        match obj {
            SceneObject::Stroke(id) => {
                if let Some(shared) = index.world().strokes.get(&id)
                    && let Some(b) = shared.stroke.brush.as_deref()
                {
                    has_any_brush = true;
                    if !b.aliased {
                        return false;
                    }
                }
            }
            SceneObject::Patch(_) => return false,
            SceneObject::Media(_) => {}
        }
    }
    for p in previews {
        if let Some(b) = p.stroke.brush.as_deref() {
            has_any_brush = true;
            if !b.aliased {
                return false;
            }
        }
    }
    has_any_brush
}
