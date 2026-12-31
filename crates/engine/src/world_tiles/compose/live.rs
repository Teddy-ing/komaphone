//! Isolated transparent-layer RGBA8 live compositors for brushes, blender previews,
//! committed fill-patch handoffs, and peer stroke previews on a single `(tile, layer)`.
//!
//! Because every cached tile stores raw transparent premultiplied Layer-L pixels (no
//! layer opacity, blend mode, or white paper baked in), all live tools composite
//! directly onto Layer L in ~0.1 ms on Frame 0 with exact alpha-lock, erase, behind,
//! and multi-layer z-order/blend-mode fidelity.
use super::super::LayerTileKey;
use super::super::index::{ChronologicalKey, LayerTileQuery, SceneObject, TileQuery, WorldSceneIndex};
use super::render::{
    PatchTileBounds, blend_replace_lerp, compute_legacy_stroke_coverage, fill_src_over, patch_tile_bounds, sample_blend_f32_bilinear, sample_gray8_bilinear,
    tile_origin_ticks,
};
use super::{GrayFrame, LiveBlendPreview, SIDE, TILE_PIXELS, err};
use crate::Result;
use crate::world_brush::{
    MAX_BRUSH_WORK_SAMPLES, RasterizedBrushStroke, composite_brush_onto_layer_rgba8_tile, rasterize_world_stroke_in_tile, world_layer_dither_noise,
};
use photocraft_scene::shared::{PatchKind, RasterPatch, SharedStroke};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, stroke_world_rect};
use photocraft_scene::{Double, Stroke, StrokeId};

#[inline]
fn has_nonzero_alpha(buf: &[u8]) -> bool {
    buf.as_chunks::<4>().0.iter().any(|p| p[3] > 0)
}

#[inline]
fn pack_layer_pixel(slot: &mut [u8], dst: [f32; 4], world_xy: (i128, i128), key: LayerTileKey, locked_alpha: Option<u8>, aliased: bool) {
    if dst[3] <= 0.0 {
        slot.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    let d = if aliased { 0.0 } else { (world_layer_dither_noise(world_xy.0, world_xy.1, key.tile.lod, key.layer) - 0.5) / 255.0 };
    let a = locked_alpha.unwrap_or_else(|| ((dst[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8);
    if a == 0 {
        slot.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    slot[0] = (((dst[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
    slot[1] = (((dst[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
    slot[2] = (((dst[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
    slot[3] = a;
}

/// Composite one live brush or legacy stroke onto an isolated transparent premultiplied `260×260`
/// RGBA8 tile for `key` (`None` base = transparent empty layer).
/// Handles Normal, Erase, Behind, Dissolve, `preserve_alpha`, and all brush blend modes directly.
/// Returns `Ok(None)` when the resulting tile has zero opaque/translucent pixels.
pub fn composite_live_brush_onto_layer_rgba8(
    key: LayerTileKey,
    stroke: &Stroke,
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: Option<&[u8]>,
    all_aliased: bool,
) -> Result<Option<Vec<u8>>> {
    let byte_len = TILE_PIXELS * 4;
    let valid_base = base_rgba8.filter(|b| b.len() == byte_len);

    if stroke.brush.is_some() {
        if let Some((live_id, live_raster)) = live_brush
            && live_id == stroke.id
            && live_raster.phys_w == TILE_PHYSICAL
            && live_raster.phys_h == TILE_PHYSICAL
        {
            return Ok(composite_brush_onto_layer_rgba8_tile(key.tile, key.layer, live_raster, valid_base, stroke.preserve_alpha, all_aliased));
        }
        let mut work = 0u64;
        if let Some(raster) = rasterize_world_stroke_in_tile(stroke, key.tile, &mut work, MAX_BRUSH_WORK_SAMPLES, false, None)? {
            return Ok(composite_brush_onto_layer_rgba8_tile(key.tile, key.layer, &raster, valid_base, stroke.preserve_alpha, all_aliased));
        }
        return Ok(valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec())));
    }

    if valid_base.is_none() && (stroke.erase || stroke.preserve_alpha) {
        return Ok(None);
    }
    if stroke.preserve_alpha && stroke.erase {
        return Ok(valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec())));
    }
    let Some(cov) = compute_legacy_stroke_coverage(stroke, key.tile, None)? else {
        return Ok(valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec())));
    };
    let mut out = match valid_base {
        Some(b) => b.to_vec(),
        None => vec![0u8; byte_len],
    };
    let color = stroke.color.rgba;
    let preserve_alpha = stroke.preserve_alpha;
    let base_wx = key.tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = key.tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));

    for py in 0..SIDE {
        let wy = base_wy.wrapping_add(py as i128);
        let row = py * SIDE;
        for px in 0..SIDE {
            let c = cov.get(row + px).copied().unwrap_or(0.0);
            if c <= 0.0 {
                continue;
            }
            let off = (row + px) * 4;
            let Some(slot) = out.get_mut(off..off + 4) else {
                continue;
            };
            let orig_a = slot[3];
            if preserve_alpha && orig_a == 0 {
                continue;
            }
            let mut dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(orig_a) / 255.0];
            if stroke.erase {
                let inv = (1.0 - c).clamp(0.0, 1.0);
                for ch in &mut dst {
                    *ch *= inv;
                }
            } else if preserve_alpha {
                let dst_a = dst[3].clamp(0.0, 1.0);
                let a = (c * color[3]).clamp(0.0, 1.0);
                let inv = 1.0 - a;
                dst[0] = ((color[0] * dst_a) * a + dst[0] * inv).clamp(0.0, dst_a);
                dst[1] = ((color[1] * dst_a) * a + dst[1] * inv).clamp(0.0, dst_a);
                dst[2] = ((color[2] * dst_a) * a + dst[2] * inv).clamp(0.0, dst_a);
            } else {
                let a = (c * color[3]).clamp(0.0, 1.0);
                let inv = 1.0 - a;
                let out_a = (a + dst[3] * inv).clamp(0.0, 1.0);
                dst[0] = (color[0] * a + dst[0] * inv).clamp(0.0, out_a);
                dst[1] = (color[1] * a + dst[1] * inv).clamp(0.0, out_a);
                dst[2] = (color[2] * a + dst[2] * inv).clamp(0.0, out_a);
                dst[3] = out_a;
            }
            let wx = base_wx.wrapping_add(px as i128);
            pack_layer_pixel(slot, dst, (wx, wy), key, preserve_alpha.then_some(orig_a), all_aliased);
        }
    }
    Ok(has_nonzero_alpha(&out).then_some(out))
}

/// Composite an active [`LiveBlendPreview`] directly onto an isolated transparent premultiplied
/// `260×260` RGBA8 tile for `key` using exact mask-weighted bilinear sampling and `blend_replace_lerp`
/// (with `preserve_alpha = layer.lock_alpha`).
pub fn composite_live_blend_onto_layer_rgba8(
    key: LayerTileKey,
    live: &LiveBlendPreview<'_>,
    base_rgba8: Option<&[u8]>,
    preserve_alpha: bool,
) -> Option<Vec<u8>> {
    let byte_len = TILE_PIXELS * 4;
    let valid_base = base_rgba8.filter(|b| b.len() == byte_len);
    let expected = (live.pixel_w as usize).saturating_mul(live.pixel_h as usize);
    if live.layer != key.layer || live.pixel_w == 0 || live.pixel_h == 0 || live.premul_rgba.len() != expected || live.mask.len() != expected {
        return valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec()));
    }
    if valid_base.is_none() && preserve_alpha {
        return None;
    }
    let (ox, oy, pt) = tile_origin_ticks(key.tile);
    let pt_d = Double::integer(pt);
    let start_x = Double::integer(live.world_rect.min_x - ox).div(pt_d).value();
    let start_y = Double::integer(live.world_rect.min_y - oy).div(pt_d).value();
    let end_x = Double::integer(live.world_rect.max_x - ox).div(pt_d).value();
    let end_y = Double::integer(live.world_rect.max_y - oy).div(pt_d).value();
    let size_x = end_x - start_x;
    let size_y = end_y - start_y;
    if !size_x.is_finite() || !size_y.is_finite() || size_x <= 0.0 || size_y <= 0.0 {
        return valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec()));
    }
    let x0 = start_x.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let x1 = end_x.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y0 = start_y.floor().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    let y1 = end_y.ceil().clamp(0.0, f64::from(TILE_PHYSICAL)) as usize;
    if x0 >= x1 || y0 >= y1 {
        return valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec()));
    }

    let mut out = match valid_base {
        Some(b) => b.to_vec(),
        None => vec![0u8; byte_len],
    };
    let pw_f = f64::from(live.pixel_w);
    let ph_f = f64::from(live.pixel_h);
    let base_wx = key.tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = key.tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));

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
            let orig_a = slot[3];
            if preserve_alpha && orig_a == 0 {
                continue;
            }
            let mut dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(orig_a) / 255.0];
            blend_replace_lerp(&mut dst, p, m, preserve_alpha);
            let wx = base_wx.wrapping_add(px as i128);
            pack_layer_pixel(slot, dst, (wx, wy), key, preserve_alpha.then_some(orig_a), false);
        }
    }
    has_nonzero_alpha(&out).then_some(out)
}

/// Stamp a newly committed `PatchKind::Fill` directly onto an isolated transparent premultiplied
/// `260×260` RGBA8 tile for `key` (exact `fill_src_over` + `patch.preserve_alpha`) for zero-latency
/// Frame-0 Paint Bucket handoff at the exact layer z-index, opacity, and blend mode.
pub fn composite_fill_patch_onto_layer_rgba8(key: LayerTileKey, patch: &RasterPatch, mask: &GrayFrame, base_rgba8: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
    let byte_len = TILE_PIXELS * 4;
    let valid_base = base_rgba8.filter(|b| b.len() == byte_len);
    let PatchKind::Fill { color, .. } = patch.kind else {
        return Ok(valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec())));
    };
    if patch.layer != key.layer || mask.width != patch.pixel_w || mask.height != patch.pixel_h || patch.pixel_w == 0 || patch.pixel_h == 0 {
        return Ok(valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec())));
    }
    if valid_base.is_none() && patch.preserve_alpha {
        return Ok(None);
    }
    let Some(PatchTileBounds { start_x, start_y, size_x, size_y, x0, x1, y0, y1 }) = patch_tile_bounds(patch, key.tile)? else {
        return Ok(valid_base.and_then(|b| has_nonzero_alpha(b).then(|| b.to_vec())));
    };
    let mut out = match valid_base {
        Some(b) => b.to_vec(),
        None => vec![0u8; byte_len],
    };
    let pw_f = f64::from(patch.pixel_w);
    let ph_f = f64::from(patch.pixel_h);
    let base_wx = key.tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = key.tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));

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
            let m = sample_gray8_bilinear(&mask.gray, mask.width, mask.height, fx, fy);
            if m <= 0.0 {
                continue;
            }
            let off = (row_base + px) * 4;
            let Some(slot) = out.get_mut(off..off + 4) else {
                continue;
            };
            let orig_a = slot[3];
            if patch.preserve_alpha && orig_a == 0 {
                continue;
            }
            let mut dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(orig_a) / 255.0];
            fill_src_over(&mut dst, color, m, patch.preserve_alpha);
            let wx = base_wx.wrapping_add(px as i128);
            pack_layer_pixel(slot, dst, (wx, wy), key, patch.preserve_alpha.then_some(orig_a), false);
        }
    }
    Ok(has_nonzero_alpha(&out).then_some(out))
}

/// Fast path compositing visible local/peer stroke previews on `key.layer` directly onto an
/// isolated transparent premultiplied `260×260` RGBA8 base tile (zero committed-stroke replay!).
/// Returns `(Option<rgba8>, rendered_preview_count)`.
pub fn composite_previews_onto_layer_rgba8(
    key: LayerTileKey,
    previews: &[SharedStroke],
    live_brush: Option<(StrokeId, &RasterizedBrushStroke)>,
    base_rgba8: Option<&[u8]>,
    all_aliased: bool,
) -> Result<(Option<Vec<u8>>, usize)> {
    let tile_rect = key.tile.physical_rect();
    let mut matching: Vec<(ChronologicalKey, usize)> = Vec::new();
    for (idx, shared) in previews.iter().enumerate() {
        if !shared.visible || shared.stroke.layer != key.layer {
            continue;
        }
        let rect = stroke_world_rect(&shared.stroke).map_err(|e| err(e.to_string()))?;
        if !rect.intersects(&tile_rect) {
            continue;
        }
        matching.push((ChronologicalKey::preview(shared.created_revision, shared.device, shared.stroke.id), idx));
    }
    if matching.is_empty() {
        let valid_base = base_rgba8.filter(|b| b.len() == TILE_PIXELS * 4 && has_nonzero_alpha(b));
        return Ok((valid_base.map(<[u8]>::to_vec), 0));
    }
    matching.sort_unstable_by_key(|(ckey, _)| *ckey);

    let mut current: Option<Vec<u8>> = None;
    let mut has_owned = false;
    let mut rendered = 0usize;
    for (_, idx) in matching {
        let Some(shared) = previews.get(idx) else {
            continue;
        };
        let input_base = if has_owned { current.as_deref() } else { base_rgba8 };
        current = composite_live_brush_onto_layer_rgba8(key, &shared.stroke, live_brush, input_base, all_aliased)?;
        has_owned = true;
        rendered = rendered.saturating_add(1);
    }
    Ok((current, rendered))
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

pub(super) fn is_layer_tile_all_aliased(index: &WorldSceneIndex, query: &LayerTileQuery, previews: &[SharedStroke], layer: u8, has_live_blend: bool) -> bool {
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
        if p.visible
            && p.stroke.layer == layer
            && let Some(b) = p.stroke.brush.as_deref()
        {
            has_any_brush = true;
            if !b.aliased {
                return false;
            }
        }
    }
    has_any_brush
}
