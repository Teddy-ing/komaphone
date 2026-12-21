use super::super::index::{ChronologicalKey, SummaryEpoch, SummaryKey};
use super::{CANCEL_STROKE_STRIDE, DecodedPatchAsset, LiveBlendPreview, PatchAssetResolver, PlanItem, RgbaFrame, SIDE, TILE_PIXELS, TileComposeParams, err};
use crate::Result;
use crate::world_brush::{MAX_BRUSH_WORK_SAMPLES, RasterizedBrushStroke, composite_brush_onto_layer, rasterize_world_stroke_in_tile, to_color_blend_mode};
use photocraft_scene::shared::media::{AssetHash, MediaFrame};
use photocraft_scene::shared::{LayerBlendMode, PatchAssetRole, PatchKind, RasterPatch, SharedMedia, SharedPatch};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey, pixel_ticks, tile_span};
use photocraft_scene::{Double, Srgba, Stroke, StrokeId, coordinates};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[inline]
pub(super) fn dither_noise(wx: i128, wy: i128, lod: u8) -> f32 {
    const DITHER_SALT: u64 = 0x0000_6469_7468_6572;
    let mut h = (wx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (wy as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= ((wx >> 64) as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= ((wy >> 64) as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= u64::from(lod).wrapping_mul(0x517C_C1B7_2722_0A95) ^ DITHER_SALT;
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    ((h >> 40) as f32) * (1.0 / 16_777_216.0)
}

#[inline]
fn tile_origin_ticks(tile: TileKey) -> (i128, i128, i128) {
    let pt = pixel_ticks(tile.lod);
    let span = tile_span(tile.lod);
    let apron = pt.saturating_mul(i128::from(TILE_APRON));
    let ox = tile.tx.saturating_mul(span).saturating_sub(apron);
    let oy = tile.ty.saturating_mul(span).saturating_sub(apron);
    (ox, oy, pt)
}
pub(super) fn run_plan_items(
    params: &TileComposeParams<'_>,
    items: &[(ChronologicalKey, PlanItem)],
    layer: &mut [[f32; 4]],
    pending_assets: &mut BTreeSet<AssetHash>,
    rendered_objects: &mut usize,
    brush_work: &mut u64,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
) -> Result<bool> {
    for (step, (_, item)) in items.iter().enumerate() {
        if (step % CANCEL_STROKE_STRIDE) == 0 && params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        match item {
            PlanItem::DirectStroke(id) => {
                if let Some(shared) = params.index.world().strokes.get(id) {
                    composite_stroke_in_tile(
                        &shared.stroke,
                        params.tile,
                        params.live_brush,
                        params.allow_parallel_brush,
                        params.cancel,
                        brush_work,
                        layer,
                        rendered_objects,
                    )?;
                    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Ok(false);
                    }
                }
            }
            PlanItem::PreviewStroke(pidx) => {
                if let Some(shared) = params.previews.get(*pidx) {
                    composite_stroke_in_tile(
                        &shared.stroke,
                        params.tile,
                        params.live_brush,
                        params.allow_parallel_brush,
                        params.cancel,
                        brush_work,
                        layer,
                        rendered_objects,
                    )?;
                    if params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Ok(false);
                    }
                }
            }
            PlanItem::DirectMedia(id) => {
                if let Some(shared) = params.index.world().media.get(id) {
                    composite_media_in_tile(shared, params.tile, params.elapsed_ms, pending_assets, resolve_media, layer, rendered_objects)?;
                }
            }
            PlanItem::DirectPatch(id) => {
                if let Some(shared) = params.index.world().patches.get(id) {
                    composite_patch_in_tile(shared, params.tile, params.patch_assets, pending_assets, layer, rendered_objects)?;
                }
            }
            PlanItem::Summary(skey, epoch) => {
                composite_summary_in_tile(*skey, epoch, params.tile, layer);
                *rendered_objects = rendered_objects.saturating_add(1);
            }
        }
    }
    Ok(!params.cancel.is_some_and(|c| c.load(Ordering::Relaxed)))
}

#[allow(clippy::too_many_arguments)]
fn composite_stroke_in_tile(
    stroke: &Stroke,
    tile: TileKey,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    allow_parallel: bool,
    cancel: Option<&AtomicBool>,
    brush_work: &mut u64,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            composite_brush_onto_layer(live_raster, layer, TILE_PHYSICAL, stroke.preserve_alpha, |_| {});
            *rendered_objects = rendered_objects.saturating_add(1);
            return Ok(());
        }
        let mut local_work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, tile, &mut local_work, MAX_BRUSH_WORK_SAMPLES, allow_parallel, cancel)? {
            *brush_work = brush_work.saturating_add(local_work);
            composite_brush_onto_layer(&raster, layer, TILE_PHYSICAL, stroke.preserve_alpha, |_| {});
            *rendered_objects = rendered_objects.saturating_add(1);
        }
    } else if rasterize_legacy_stroke_in_tile(stroke, tile, layer)? {
        *rendered_objects = rendered_objects.saturating_add(1);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Bilinear RasterPatch (`Blend` & `Fill`) and `LiveBlendPreview` compositing
// ---------------------------------------------------------------------------

#[inline]
fn sample_gray8_bilinear(gray: &[u8], w: u32, h: u32, fx: f64, fy: f64) -> f32 {
    if w == 0 || h == 0 {
        return 0.0;
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let g = |x: usize, y: usize| -> f32 { gray.get(y.saturating_mul(ws).saturating_add(x)).copied().map_or(0.0, |v| f32::from(v) / 255.0) };
    let v00 = g(x0, y0);
    let v10 = g(x1, y0);
    let v01 = g(x0, y1);
    let v11 = g(x1, y1);
    let top = v00 + (v10 - v00) * tx;
    let bot = v01 + (v11 - v01) * tx;
    (top + (bot - top) * ty).clamp(0.0, 1.0)
}

/// Mask-weighted bilinear sample of a premultiplied RGBA8 blend patch paired with its Gray8 mask.
/// Returns `Some((premul_rgba, mask))` with `premul = sum(w_i * m_i * p_i) / sum(w_i * m_i)` so
/// untouched `[0, 0, 0, 0]` neighbors (`m_i == 0`) never darken fringes at non-1:1 zoom.
#[inline]
fn sample_blend_rgba8_bilinear(rgba: &[u8], mask: &[u8], w: u32, h: u32, fx: f64, fy: f64) -> Option<([f32; 4], f32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let taps = [(x0, y0, (1.0 - tx) * (1.0 - ty)), (x1, y0, tx * (1.0 - ty)), (x0, y1, (1.0 - tx) * ty), (x1, y1, tx * ty)];
    let mut sum_wm = 0.0f32;
    let mut acc = [0.0f32; 4];
    for (x, y, wt) in taps {
        if wt <= 0.0 {
            continue;
        }
        let idx = y.saturating_mul(ws).saturating_add(x);
        let m = mask.get(idx).copied().map_or(0.0, |v| f32::from(v) / 255.0);
        let wm = wt * m;
        if wm <= 0.0 {
            continue;
        }
        let off = idx.saturating_mul(4);
        let p = match rgba.get(off..off + 4) {
            Some(c) => {
                let a = f32::from(c[3]) / 255.0;
                [(f32::from(c[0]) / 255.0).min(a), (f32::from(c[1]) / 255.0).min(a), (f32::from(c[2]) / 255.0).min(a), a]
            }
            None => [0.0; 4],
        };
        sum_wm += wm;
        for c in 0..4 {
            acc[c] += wm * p[c];
        }
    }
    let m = sum_wm.clamp(0.0, 1.0);
    if sum_wm <= 1e-6 {
        return None;
    }
    let inv = 1.0 / sum_wm;
    let a = (acc[3] * inv).clamp(0.0, 1.0);
    Some(([(acc[0] * inv).clamp(0.0, a), (acc[1] * inv).clamp(0.0, a), (acc[2] * inv).clamp(0.0, a), a], m))
}

/// Mask-weighted bilinear sample of a live premultiplied `[f32; 4]` blend buffer + `f32` mask.
#[inline]
fn sample_blend_f32_bilinear(buf: &[[f32; 4]], mask: &[f32], w: u32, h: u32, fx: f64, fy: f64) -> Option<([f32; 4], f32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let max_x = (w - 1) as f64;
    let max_y = (h - 1) as f64;
    let cx = fx.clamp(0.0, max_x);
    let cy = fy.clamp(0.0, max_y);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min((w - 1) as usize);
    let y1 = (y0 + 1).min((h - 1) as usize);
    let tx = (cx - x0 as f64) as f32;
    let ty = (cy - y0 as f64) as f32;
    let ws = w as usize;
    let taps = [(x0, y0, (1.0 - tx) * (1.0 - ty)), (x1, y0, tx * (1.0 - ty)), (x0, y1, (1.0 - tx) * ty), (x1, y1, tx * ty)];
    let mut sum_wm = 0.0f32;
    let mut acc = [0.0f32; 4];
    for (x, y, wt) in taps {
        if wt <= 0.0 {
            continue;
        }
        let idx = y.saturating_mul(ws).saturating_add(x);
        let m = mask.get(idx).copied().filter(|v| v.is_finite()).unwrap_or(0.0).clamp(0.0, 1.0);
        let wm = wt * m;
        if wm <= 0.0 {
            continue;
        }
        let p = match buf.get(idx) {
            Some(p) => {
                let a = if p[3].is_finite() { p[3].clamp(0.0, 1.0) } else { 0.0 };
                let ch = |v: f32| if v.is_finite() { v.clamp(0.0, a) } else { 0.0 };
                [ch(p[0]), ch(p[1]), ch(p[2]), a]
            }
            None => [0.0; 4],
        };
        sum_wm += wm;
        for c in 0..4 {
            acc[c] += wm * p[c];
        }
    }
    let m = sum_wm.clamp(0.0, 1.0);
    if sum_wm <= 1e-6 {
        return None;
    }
    let inv = 1.0 / sum_wm;
    let a = (acc[3] * inv).clamp(0.0, 1.0);
    Some(([(acc[0] * inv).clamp(0.0, a), (acc[1] * inv).clamp(0.0, a), (acc[2] * inv).clamp(0.0, a), a], m))
}

struct PatchTileBounds {
    start_x: f64,
    start_y: f64,
    size_x: f64,
    size_y: f64,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
}

#[inline]
fn patch_tile_bounds(patch: &RasterPatch, tile: TileKey) -> Result<Option<PatchTileBounds>> {
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let p0 = coordinates::point(&patch.anchor, patch.offset).map_err(|e| err(e.to_string()))?;
    let p1 = coordinates::point(&patch.anchor, [patch.offset[0] + patch.width, patch.offset[1] + patch.height]).map_err(|e| err(e.to_string()))?;
    let start_x = Double::integer(p0.x.0 - ox).div(pt_d).value();
    let start_y = Double::integer(p0.y.0 - oy).div(pt_d).value();
    let end_x = Double::integer(p1.x.0 - ox).div(pt_d).value();
    let end_y = Double::integer(p1.y.0 - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return Ok(None);
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return Ok(None);
    }
    Ok(Some(PatchTileBounds { start_x, start_y, size_x, size_y, x0, x1, y0, y1 }))
}

#[inline]
fn blend_replace_lerp(dst: &mut [f32; 4], patch_premul: [f32; 4], mask: f32, preserve_alpha: bool) {
    let m = mask.clamp(0.0, 1.0);
    if m <= 0.0 {
        return;
    }
    let pa = patch_premul[3].clamp(0.0, 1.0);
    let pr = patch_premul[0].clamp(0.0, pa);
    let pg = patch_premul[1].clamp(0.0, pa);
    let pb = patch_premul[2].clamp(0.0, pa);
    let inv = 1.0 - m;
    if preserve_alpha {
        let dst_a = dst[3].clamp(0.0, 1.0);
        if dst_a <= 1e-6 || pa <= 1e-6 {
            return;
        }
        let inv_pa = 1.0 / pa;
        let sr = (pr * inv_pa).clamp(0.0, 1.0);
        let sg = (pg * inv_pa).clamp(0.0, 1.0);
        let sb = (pb * inv_pa).clamp(0.0, 1.0);
        dst[0] = (dst[0] * inv + (sr * dst_a) * m).clamp(0.0, dst_a);
        dst[1] = (dst[1] * inv + (sg * dst_a) * m).clamp(0.0, dst_a);
        dst[2] = (dst[2] * inv + (sb * dst_a) * m).clamp(0.0, dst_a);
        dst[3] = dst_a;
    } else {
        let a = (dst[3] * inv + pa * m).clamp(0.0, 1.0);
        dst[0] = (dst[0] * inv + pr * m).clamp(0.0, a);
        dst[1] = (dst[1] * inv + pg * m).clamp(0.0, a);
        dst[2] = (dst[2] * inv + pb * m).clamp(0.0, a);
        dst[3] = a;
    }
}

#[inline]
fn fill_src_over(dst: &mut [f32; 4], color: Srgba, mask: f32, preserve_alpha: bool) {
    let m = mask.clamp(0.0, 1.0);
    let src_a = (color.rgba[3].clamp(0.0, 1.0) * m).clamp(0.0, 1.0);
    if src_a <= 0.0 {
        return;
    }
    let cr = color.rgba[0].clamp(0.0, 1.0);
    let cg = color.rgba[1].clamp(0.0, 1.0);
    let cb = color.rgba[2].clamp(0.0, 1.0);
    let inv = 1.0 - src_a;
    if preserve_alpha {
        let dst_a = dst[3].clamp(0.0, 1.0);
        if dst_a <= 1e-6 {
            return;
        }
        dst[0] = ((cr * dst_a) * src_a + dst[0] * inv).clamp(0.0, dst_a);
        dst[1] = ((cg * dst_a) * src_a + dst[1] * inv).clamp(0.0, dst_a);
        dst[2] = ((cb * dst_a) * src_a + dst[2] * inv).clamp(0.0, dst_a);
        dst[3] = dst_a;
    } else {
        let a = (src_a + dst[3] * inv).clamp(0.0, 1.0);
        dst[0] = (cr * src_a + dst[0] * inv).clamp(0.0, a);
        dst[1] = (cg * src_a + dst[1] * inv).clamp(0.0, a);
        dst[2] = (cb * src_a + dst[2] * inv).clamp(0.0, a);
        dst[3] = a;
    }
}

fn composite_patch_in_tile(
    shared: &SharedPatch,
    tile: TileKey,
    patch_assets: Option<&PatchAssetResolver<'_>>,
    pending_assets: &mut BTreeSet<AssetHash>,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    let patch = &shared.patch;
    let Some(PatchTileBounds { start_x, start_y, size_x, size_y, x0, x1, y0, y1 }) = patch_tile_bounds(patch, tile)? else {
        return Ok(());
    };
    let Some(resolve) = patch_assets else {
        for (hash, _) in patch.asset_hashes() {
            pending_assets.insert(hash);
        }
        return Ok(());
    };

    match &patch.kind {
        PatchKind::Blend { asset, mask_asset, .. } => {
            let rgba_opt = resolve(*asset, PatchAssetRole::Rgba8)?;
            let mask_opt = resolve(*mask_asset, PatchAssetRole::Gray8)?;
            let mut missing = false;
            let rgba = match rgba_opt {
                Some(DecodedPatchAsset::Rgba(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => Some(f),
                _ => {
                    pending_assets.insert(*asset);
                    missing = true;
                    None
                }
            };
            let mask = match mask_opt {
                Some(DecodedPatchAsset::Gray(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => Some(f),
                _ => {
                    pending_assets.insert(*mask_asset);
                    missing = true;
                    None
                }
            };
            if missing {
                return Ok(());
            }
            let (Some(rgba), Some(mask)) = (rgba, mask) else {
                return Ok(());
            };
            let pw_f = f64::from(patch.pixel_w);
            let ph_f = f64::from(patch.pixel_h);
            for py in y0..y1 {
                let v = (py as f64 + 0.5 - start_y) / size_y;
                if !(0.0..1.0).contains(&v) {
                    continue;
                }
                let fy = v * ph_f - 0.5;
                let row_base = py * SIDE;
                for px in x0..x1 {
                    let u = (px as f64 + 0.5 - start_x) / size_x;
                    if !(0.0..1.0).contains(&u) {
                        continue;
                    }
                    let fx = u * pw_f - 0.5;
                    let Some((p, m)) = sample_blend_rgba8_bilinear(&rgba.rgba, &mask.gray, rgba.width, rgba.height, fx, fy) else {
                        continue;
                    };
                    if let Some(dst) = layer.get_mut(row_base + px) {
                        blend_replace_lerp(dst, p, m, patch.preserve_alpha);
                    }
                }
            }
            *rendered_objects = rendered_objects.saturating_add(1);
        }
        PatchKind::Fill { color, mask_asset, .. } => {
            let mask = match resolve(*mask_asset, PatchAssetRole::Gray8)? {
                Some(DecodedPatchAsset::Gray(f)) if f.width == patch.pixel_w && f.height == patch.pixel_h => f,
                _ => {
                    pending_assets.insert(*mask_asset);
                    return Ok(());
                }
            };
            let pw_f = f64::from(patch.pixel_w);
            let ph_f = f64::from(patch.pixel_h);
            for py in y0..y1 {
                let v = (py as f64 + 0.5 - start_y) / size_y;
                if !(0.0..1.0).contains(&v) {
                    continue;
                }
                let fy = v * ph_f - 0.5;
                let row_base = py * SIDE;
                for px in x0..x1 {
                    let u = (px as f64 + 0.5 - start_x) / size_x;
                    if !(0.0..1.0).contains(&u) {
                        continue;
                    }
                    let fx = u * pw_f - 0.5;
                    let m = sample_gray8_bilinear(&mask.gray, mask.width, mask.height, fx, fy);
                    if m <= 0.0 {
                        continue;
                    }
                    if let Some(dst) = layer.get_mut(row_base + px) {
                        fill_src_over(dst, *color, m, patch.preserve_alpha);
                    }
                }
            }
            *rendered_objects = rendered_objects.saturating_add(1);
        }
    }
    Ok(())
}

pub(super) fn composite_live_blend_in_tile(live: &LiveBlendPreview<'_>, tile: TileKey, layer: &mut [[f32; 4]], preserve_alpha: bool) {
    let expected = (live.pixel_w as usize).saturating_mul(live.pixel_h as usize);
    if live.pixel_w == 0 || live.pixel_h == 0 || live.premul_rgba.len() != expected || live.mask.len() != expected {
        return;
    }
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let start_x = Double::integer(live.world_rect.min_x - ox).div(pt_d).value();
    let start_y = Double::integer(live.world_rect.min_y - oy).div(pt_d).value();
    let end_x = Double::integer(live.world_rect.max_x - ox).div(pt_d).value();
    let end_y = Double::integer(live.world_rect.max_y - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return;
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let pw_f = f64::from(live.pixel_w);
    let ph_f = f64::from(live.pixel_h);
    for py in y0..y1 {
        let v = (py as f64 + 0.5 - start_y) / size_y;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let fy = v * ph_f - 0.5;
        let row_base = py * SIDE;
        for px in x0..x1 {
            let u = (px as f64 + 0.5 - start_x) / size_x;
            if !(0.0..1.0).contains(&u) {
                continue;
            }
            let fx = u * pw_f - 0.5;
            let Some((p, m)) = sample_blend_f32_bilinear(live.premul_rgba, live.mask, live.pixel_w, live.pixel_h, fx, fy) else {
                continue;
            };
            if let Some(dst) = layer.get_mut(row_base + px) {
                blend_replace_lerp(dst, p, m, preserve_alpha);
            }
        }
    }
}

#[inline]
fn blend_live_onto_opaque_base(dst: &mut [f32; 4], patch_premul: [f32; 4], mask: f32) {
    let m = mask.clamp(0.0, 1.0);
    if m <= 0.0 {
        return;
    }
    let pa = patch_premul[3].clamp(0.0, 1.0);
    let pr = patch_premul[0].clamp(0.0, pa);
    let pg = patch_premul[1].clamp(0.0, pa);
    let pb = patch_premul[2].clamp(0.0, pa);
    let inv_pa = 1.0 - pa;
    let over_a = (pa + dst[3] * inv_pa).clamp(0.0, 1.0);
    let over_r = (pr + dst[0] * inv_pa).clamp(0.0, over_a);
    let over_g = (pg + dst[1] * inv_pa).clamp(0.0, over_a);
    let over_b = (pb + dst[2] * inv_pa).clamp(0.0, over_a);
    let inv_m = 1.0 - m;
    let out_a = (dst[3] * inv_m + over_a * m).clamp(0.0, 1.0);
    dst[0] = (dst[0] * inv_m + over_r * m).clamp(0.0, out_a);
    dst[1] = (dst[1] * inv_m + over_g * m).clamp(0.0, out_a);
    dst[2] = (dst[2] * inv_m + over_b * m).clamp(0.0, out_a);
    dst[3] = out_a;
}

/// Immediate non-blocking fallback composite of an active [`LiveBlendPreview`] onto a cached
/// committed `260×260` RGBA8 base tile using mask-weighted bilinear sampling while split bands warm.
pub(super) fn composite_live_blend_onto_rgba8(live: &LiveBlendPreview<'_>, tile: TileKey, base_rgba8: &[u8]) -> Vec<u8> {
    let mut out = if base_rgba8.len() == TILE_PIXELS * 4 { base_rgba8.to_vec() } else { vec![255u8; TILE_PIXELS * 4] };
    let expected = (live.pixel_w as usize).saturating_mul(live.pixel_h as usize);
    if live.pixel_w == 0 || live.pixel_h == 0 || live.premul_rgba.len() != expected || live.mask.len() != expected {
        return out;
    }
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let start_x = Double::integer(live.world_rect.min_x - ox).div(pt_d).value();
    let start_y = Double::integer(live.world_rect.min_y - oy).div(pt_d).value();
    let end_x = Double::integer(live.world_rect.max_x - ox).div(pt_d).value();
    let end_y = Double::integer(live.world_rect.max_y - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return out;
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return out;
    }
    let pw_f = f64::from(live.pixel_w);
    let ph_f = f64::from(live.pixel_h);
    let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    for py in y0..y1 {
        let v = (py as f64 + 0.5 - start_y) / size_y;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let fy = v * ph_f - 0.5;
        let wy = base_wy.wrapping_add(py as i128);
        let row_base = py * SIDE;
        for px in x0..x1 {
            let u = (px as f64 + 0.5 - start_x) / size_x;
            if !(0.0..1.0).contains(&u) {
                continue;
            }
            let fx = u * pw_f - 0.5;
            let Some((p, m)) = sample_blend_f32_bilinear(live.premul_rgba, live.mask, live.pixel_w, live.pixel_h, fx, fy) else {
                continue;
            };
            let off = (row_base + px) * 4;
            let Some(slot) = out.get_mut(off..off + 4) else {
                continue;
            };
            let mut dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(slot[3]) / 255.0];
            blend_live_onto_opaque_base(&mut dst, p, m);
            let wx = base_wx.wrapping_add(px as i128);
            let d = (dither_noise(wx, wy, tile.lod) - 0.5) / 255.0;
            let a = ((dst[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8;
            slot[0] = (((dst[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[1] = (((dst[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[2] = (((dst[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[3] = a;
        }
    }
    out
}

/// Exact tile-space antialiased round-capsule rasterizer for legacy (`brush: None`) strokes.
/// Handles both normal scale and `10^24×` deep-zoom ancestor strokes cleanly in `106`-bit `Double`.
pub(super) fn compute_legacy_stroke_coverage(stroke: &Stroke, tile: TileKey) -> Result<Option<Vec<f32>>> {
    if stroke.points.is_empty() {
        return Ok(None);
    }
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let anchor_unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
    let pt_d = Double::integer(pt);
    let scale = Double::integer(anchor_unit).div(pt_d).value();
    if !scale.is_finite() || scale <= 0.0 {
        return Ok(None);
    }
    let width = stroke.width * scale;
    if !width.is_finite() || width <= 0.0 {
        return Ok(None);
    }

    let worlds: Vec<photocraft_scene::Point> =
        stroke.points.iter().map(|p| coordinates::point(&stroke.anchor, *p)).collect::<std::result::Result<_, _>>().map_err(|e| err(e.to_string()))?;

    let mut cov = vec![0.0f32; TILE_PIXELS];
    let mut touched = false;

    if width > 2048.0 {
        let radius = Double::integer(anchor_unit).mul(Double::scalar(stroke.width * 0.5)).div(pt_d);
        if worlds.len() == 1 {
            if let Some(&w0) = worlds.first() {
                touched |= raster_huge_capsule(w0, w0, ox, oy, pt_d, radius, &mut cov);
            }
        } else {
            for pair in worlds.windows(2) {
                if let [a, b] = pair {
                    touched |= raster_huge_capsule(*a, *b, ox, oy, pt_d, radius, &mut cov);
                }
            }
        }
    } else {
        let pts: Vec<[f64; 2]> =
            worlds.iter().map(|w| [Double::integer(w.x.0 - ox).div(pt_d).value(), Double::integer(w.y.0 - oy).div(pt_d).value()]).collect();
        let outer = if width < 1.0 { 1.0 } else { width * 0.5 + 0.5 };
        let sub_scale = if width < 1.0 { width } else { 1.0 };
        if pts.len() == 1 {
            if let Some(&p) = pts.first() {
                touched |= raster_capsule_f64(p, p, outer, sub_scale, &mut cov);
            }
        } else {
            for pair in pts.windows(2) {
                if let [a, b] = pair {
                    touched |= raster_capsule_f64(*a, *b, outer, sub_scale, &mut cov);
                }
            }
        }
    }

    Ok(touched.then_some(cov))
}

pub(super) fn rasterize_legacy_stroke_in_tile(stroke: &Stroke, tile: TileKey, layer: &mut [[f32; 4]]) -> Result<bool> {
    let Some(cov) = compute_legacy_stroke_coverage(stroke, tile)? else {
        return Ok(false);
    };
    let color = stroke.color.rgba;
    let preserve_alpha = stroke.preserve_alpha;
    for (dst, &c) in layer.iter_mut().zip(&cov) {
        if c <= 0.0 {
            continue;
        }
        if stroke.erase {
            if preserve_alpha {
                continue;
            }
            let inv = 1.0 - c;
            for ch in dst.iter_mut() {
                *ch *= inv;
            }
        } else if preserve_alpha {
            let dst_a = dst[3].clamp(0.0, 1.0);
            if dst_a <= 1e-6 {
                continue;
            }
            let a = (c * color[3]).clamp(0.0, 1.0);
            let inv = 1.0 - a;
            dst[0] = ((color[0] * dst_a) * a + dst[0] * inv).clamp(0.0, dst_a);
            dst[1] = ((color[1] * dst_a) * a + dst[1] * inv).clamp(0.0, dst_a);
            dst[2] = ((color[2] * dst_a) * a + dst[2] * inv).clamp(0.0, dst_a);
        } else {
            let a = (c * color[3]).clamp(0.0, 1.0);
            let inv = 1.0 - a;
            dst[0] = color[0] * a + dst[0] * inv;
            dst[1] = color[1] * a + dst[1] * inv;
            dst[2] = color[2] * a + dst[2] * inv;
            dst[3] = a + dst[3] * inv;
        }
    }
    Ok(true)
}

fn raster_capsule_f64(a: [f64; 2], b: [f64; 2], outer: f64, sub_scale: f64, cov: &mut [f32]) -> bool {
    let min_x = (a[0].min(b[0]) - outer).floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let max_x = (a[0].max(b[0]) + outer).ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let min_y = (a[1].min(b[1]) - outer).floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let max_y = (a[1].max(b[1]) + outer).ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if min_x >= max_x || min_y >= max_y {
        return false;
    }
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    let outer2 = outer * outer;
    let mut touched = false;
    for py in min_y..max_y {
        let y = py as f64 + 0.5;
        let row = py * SIDE;
        for px in min_x..max_x {
            let x = px as f64 + 0.5;
            let d2 = if len2 <= 1e-18 {
                let rx = x - a[0];
                let ry = y - a[1];
                rx * rx + ry * ry
            } else {
                let t = (((x - a[0]) * dx + (y - a[1]) * dy) / len2).clamp(0.0, 1.0);
                let rx = x - (a[0] + dx * t);
                let ry = y - (a[1] + dy * t);
                rx * rx + ry * ry
            };
            if d2 >= outer2 {
                continue;
            }
            let c = ((outer - d2.sqrt()).clamp(0.0, 1.0) * sub_scale) as f32;
            if let Some(slot) = cov.get_mut(row + px)
                && c > *slot
            {
                *slot = c;
                touched = true;
            }
        }
    }
    touched
}

/// Exact `106`-bit `Double` capsule distance against a `260×260` tile for huge ancestor strokes.
fn raster_huge_capsule(wa: photocraft_scene::Point, wb: photocraft_scene::Point, ox: i128, oy: i128, pt_d: Double, radius: Double, cov: &mut [f32]) -> bool {
    let ax = Double::integer(wa.x.0 - ox).div(pt_d);
    let ay = Double::integer(wa.y.0 - oy).div(pt_d);
    let bx = Double::integer(wb.x.0 - ox).div(pt_d);
    let by = Double::integer(wb.y.0 - oy).div(pt_d);
    let dx = bx.sub(ax);
    let dy = by.sub(ay);
    let len2 = dx.mul(dx).add(dy.mul(dy));
    let len_val = len2.value();

    let dist_at = |x: f64, y: f64| -> f64 {
        let px = Double::scalar(x);
        let py = Double::scalar(y);
        let (rx, ry) = if len_val <= 1e-18 {
            (px.sub(ax), py.sub(ay))
        } else {
            let num = px.sub(ax).mul(dx).add(py.sub(ay).mul(dy));
            let t = num.div(len2).value().clamp(0.0, 1.0);
            let td = Double::scalar(t);
            (px.sub(ax.add(dx.mul(td))), py.sub(ay.add(dy.mul(td))))
        };
        let d2 = rx.mul(rx).add(ry.mul(ry)).value();
        if d2 <= 0.0 { 0.0 } else { d2.sqrt() }
    };

    let r_val = radius.value();
    let s = f64::from(TILE_PHYSICAL);
    let c0 = dist_at(0.5, 0.5);
    let c1 = dist_at(s - 0.5, 0.5);
    let c2 = dist_at(0.5, s - 0.5);
    let c3 = dist_at(s - 0.5, s - 0.5);
    let max_c = c0.max(c1).max(c2).max(c3);
    let min_c = c0.min(c1).min(c2).min(c3);
    if max_c <= r_val - 1.0 {
        cov.fill(1.0);
        return true;
    }
    let tile_diag = s * std::f64::consts::SQRT_2;
    if min_c >= r_val + tile_diag + 2.0 {
        return false;
    }

    let outer = r_val + 0.5;
    let mut touched = false;
    for py in 0..SIDE {
        let y = py as f64 + 0.5;
        let row = py * SIDE;
        for px in 0..SIDE {
            let d = dist_at(px as f64 + 0.5, y);
            if d >= outer {
                continue;
            }
            let c = (outer - d).clamp(0.0, 1.0) as f32;
            if let Some(slot) = cov.get_mut(row + px)
                && c > *slot
            {
                *slot = c;
                touched = true;
            }
        }
    }
    touched
}

fn composite_media_in_tile(
    shared: &SharedMedia,
    tile: TileKey,
    elapsed_ms: u64,
    pending_assets: &mut BTreeSet<AssetHash>,
    resolve_media: &mut dyn FnMut(&MediaFrame) -> Result<Option<Arc<RgbaFrame>>>,
    layer: &mut [[f32; 4]],
    rendered_objects: &mut usize,
) -> Result<()> {
    let media = &shared.media;
    let (_, descriptor) = media.frame_at(elapsed_ms).map_err(|e| err(e.to_string()))?;
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_d = Double::integer(pt);
    let p0 = coordinates::point(&media.anchor, media.offset).map_err(|e| err(e.to_string()))?;
    let p1 = coordinates::point(&media.anchor, [media.offset[0] + media.width, media.offset[1] + media.height]).map_err(|e| err(e.to_string()))?;
    let start_x = Double::integer(p0.x.0 - ox).div(pt_d).value();
    let start_y = Double::integer(p0.y.0 - oy).div(pt_d).value();
    let end_x = Double::integer(p1.x.0 - ox).div(pt_d).value();
    let end_y = Double::integer(p1.y.0 - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return Ok(());
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return Ok(());
    }

    let Some(frame) = resolve_media(descriptor)? else {
        pending_assets.insert(descriptor.hash);
        return Ok(());
    };
    if frame.width == 0 || frame.height == 0 {
        return Ok(());
    }

    for py in y0..y1 {
        let v = (py as f64 + 0.5 - start_y) / size_y;
        if !(0.0..1.0).contains(&v) {
            continue;
        }
        let sy = ((v * f64::from(frame.height)).floor() as usize).min(frame.height.saturating_sub(1) as usize);
        let row_base = py * SIDE;
        let src_row = sy.saturating_mul(frame.width as usize);
        for px in x0..x1 {
            let u = (px as f64 + 0.5 - start_x) / size_x;
            if !(0.0..1.0).contains(&u) {
                continue;
            }
            let sx = ((u * f64::from(frame.width)).floor() as usize).min(frame.width.saturating_sub(1) as usize);
            let off = src_row.saturating_add(sx).saturating_mul(4);
            let Some(src) = frame.rgba.get(off..off + 4) else { continue };
            let a = f32::from(src[3]) / 255.0;
            if a <= 0.0 {
                continue;
            }
            let inv = 1.0 - a;
            if let Some(dst) = layer.get_mut(row_base + px) {
                if media.preserve_alpha {
                    let dst_a = dst[3].clamp(0.0, 1.0);
                    if dst_a <= 1e-6 {
                        continue;
                    }
                    dst[0] = ((f32::from(src[0]) / 255.0 * dst_a) * a + dst[0] * inv).clamp(0.0, dst_a);
                    dst[1] = ((f32::from(src[1]) / 255.0 * dst_a) * a + dst[1] * inv).clamp(0.0, dst_a);
                    dst[2] = ((f32::from(src[2]) / 255.0 * dst_a) * a + dst[2] * inv).clamp(0.0, dst_a);
                } else {
                    dst[0] = f32::from(src[0]) / 255.0 * a + dst[0] * inv;
                    dst[1] = f32::from(src[1]) / 255.0 * a + dst[1] * inv;
                    dst[2] = f32::from(src[2]) / 255.0 * a + dst[2] * inv;
                    dst[3] = a + dst[3] * inv;
                }
            }
        }
    }
    *rendered_objects = rendered_objects.saturating_add(1);
    Ok(())
}

fn composite_summary_in_tile(skey: SummaryKey, epoch: &SummaryEpoch, tile: TileKey, layer: &mut [[f32; 4]]) {
    let (ox, oy, pt) = tile_origin_ticks(tile);
    let pt_f = pt as f64;
    if pt_f <= 0.0 {
        return;
    }
    for &(sub_idx, px) in &epoch.cells {
        if px[3] <= 0.0 {
            continue;
        }
        let rect = skey.subcell_rect(sub_idx);
        let sx0 = ((rect.min_x - ox) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sy0 = ((rect.min_y - oy) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sx1 = ((rect.max_x - ox) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        let sy1 = ((rect.max_y - oy) as f64 / pt_f).clamp(0.0, f64::from(TILE_PHYSICAL));
        if sx0 >= sx1 || sy0 >= sy1 {
            continue;
        }
        let ix0 = sx0.floor() as usize;
        let ix1 = (sx1.ceil() as usize).min(SIDE);
        let iy0 = sy0.floor() as usize;
        let iy1 = (sy1.ceil() as usize).min(SIDE);
        for py in iy0..iy1 {
            let oy_frac = (sy1.min((py + 1) as f64) - sy0.max(py as f64)).clamp(0.0, 1.0) as f32;
            let row = py * SIDE;
            for pxx in ix0..ix1 {
                let ox_frac = (sx1.min((pxx + 1) as f64) - sx0.max(pxx as f64)).clamp(0.0, 1.0) as f32;
                let w = ox_frac * oy_frac;
                if w <= 0.0 {
                    continue;
                }
                let sa = (px[3] * w).clamp(0.0, 1.0);
                let inv = 1.0 - sa;
                if let Some(dst) = layer.get_mut(row + pxx) {
                    dst[0] = (px[0] * w + dst[0] * inv).clamp(0.0, 1.0);
                    dst[1] = (px[1] * w + dst[1] * inv).clamp(0.0, 1.0);
                    dst[2] = (px[2] * w + dst[2] * inv).clamp(0.0, 1.0);
                    dst[3] = (sa + dst[3] * inv).clamp(0.0, 1.0);
                }
            }
        }
    }
}

#[inline]
pub(super) fn src_over_layer(dst: &mut [[f32; 4]], src: &[[f32; 4]]) {
    for (d, s) in dst.iter_mut().zip(src) {
        let a = s[3];
        if a <= 0.0 {
            continue;
        }
        let inv = 1.0 - a;
        let out_a = (a + d[3] * inv).clamp(0.0, 1.0);
        d[0] = (s[0] + d[0] * inv).clamp(0.0, out_a);
        d[1] = (s[1] + d[1] * inv).clamp(0.0, out_a);
        d[2] = (s[2] + d[2] * inv).clamp(0.0, out_a);
        d[3] = out_a;
    }
}

#[inline]
pub(super) fn src_over_layer_opacity(dst: &mut [[f32; 4]], src: &[[f32; 4]], opacity: f32) {
    let op = opacity.clamp(0.0, 1.0);
    if op <= 0.0 {
        return;
    }
    if (op - 1.0).abs() <= 1e-6 {
        src_over_layer(dst, src);
        return;
    }
    for (d, s) in dst.iter_mut().zip(src) {
        let a = (s[3] * op).clamp(0.0, 1.0);
        if a <= 0.0 {
            continue;
        }
        let inv = 1.0 - a;
        let out_a = (a + d[3] * inv).clamp(0.0, 1.0);
        d[0] = (s[0] * op + d[0] * inv).clamp(0.0, out_a);
        d[1] = (s[1] * op + d[1] * inv).clamp(0.0, out_a);
        d[2] = (s[2] * op + d[2] * inv).clamp(0.0, out_a);
        d[3] = out_a;
    }
}

/// Composite one isolated premultiplied pixel `src` onto premultiplied `dst` with a
/// non-Normal `color_mode` and clamped layer opacity `op` using the W3C premul combine formula.
/// Skips `eff_a <= 0.0` (and `src[3] <= 1e-6`) so empty layer pixels produce zero artifacts.
#[inline]
pub(crate) fn blend_layer_pixel_over(dst: &mut [f32; 4], src: [f32; 4], color_mode: photocraft_color::BlendMode, op: f32) {
    let eff_a = (src[3] * op).clamp(0.0, 1.0);
    if eff_a <= 0.0 || src[3] <= 1e-6 {
        return;
    }
    let dst_a = dst[3].clamp(0.0, 1.0);
    if dst_a <= 1e-6 {
        let sr = (src[0] * op).clamp(0.0, eff_a);
        let sg = (src[1] * op).clamp(0.0, eff_a);
        let sb = (src[2] * op).clamp(0.0, eff_a);
        *dst = [sr, sg, sb, eff_a];
        return;
    }
    let inv_src_a = 1.0 / src[3];
    let src_rgb = [(src[0] * inv_src_a).clamp(0.0, 1.0), (src[1] * inv_src_a).clamp(0.0, 1.0), (src[2] * inv_src_a).clamp(0.0, 1.0)];
    let inv_dst_a = 1.0 / dst_a;
    let dst_rgb = [(dst[0] * inv_dst_a).clamp(0.0, 1.0), (dst[1] * inv_dst_a).clamp(0.0, 1.0), (dst[2] * inv_dst_a).clamp(0.0, 1.0)];
    let b = photocraft_color::blend::blend_rgb(color_mode, dst_rgb, src_rgb);
    let out_a = (eff_a + dst_a * (1.0 - eff_a)).clamp(0.0, 1.0);
    let inv_eff = 1.0 - eff_a;
    let inv_dst = 1.0 - dst_a;
    let ea_da = eff_a * dst_a;
    dst[0] = (inv_eff * dst[0] + inv_dst * (src_rgb[0] * eff_a) + ea_da * b[0]).clamp(0.0, out_a);
    dst[1] = (inv_eff * dst[1] + inv_dst * (src_rgb[1] * eff_a) + ea_da * b[1]).clamp(0.0, out_a);
    dst[2] = (inv_eff * dst[2] + inv_dst * (src_rgb[2] * eff_a) + ea_da * b[2]).clamp(0.0, out_a);
    dst[3] = out_a;
}

/// Composite an isolated premultiplied layer buffer `src` onto `dst` with `(mode, opacity)`.
/// Zero-allocation fast path delegates `LayerBlendMode::Normal` directly to [`src_over_layer_opacity`].
#[inline]
pub(super) fn blend_layer_over(dst: &mut [[f32; 4]], src: &[[f32; 4]], mode: LayerBlendMode, opacity: f32) {
    let op = opacity.clamp(0.0, 1.0);
    if op <= 0.0 {
        return;
    }
    if mode.is_normal() {
        src_over_layer_opacity(dst, src, op);
        return;
    }
    let color_mode = to_color_blend_mode(mode);
    for (d, &s) in dst.iter_mut().zip(src) {
        blend_layer_pixel_over(d, s, color_mode, op);
    }
}
