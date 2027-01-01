use super::convert::{blend_mode_to_paint, decode_gray_tile_png, generate_procedural_tip, mask_mode_to_paint, pattern_style_to_paint};
use super::dab_cache::{DAB_CHUNK, ResolvedStrokeDabs, StrokeDabCache, global_stroke_dab_cache, rects_intersect, resolve_stroke_dabs};
use super::{DITHER_SALT, DoubleExt, MAX_STROKE_DABS, NOISE_SALT, SMALL_TIP_RADIUS, SUBPIXEL, TIP_EDGE_PX, TIP_SHAPE, WORLD_BRUSH_TILE, err};
use crate::Result;
use photocraft_color::BlendMode;
use photocraft_paint::{
    Dab, MaskMode, StrokePoint,
    dynamics::DabGenerator,
    grid_center,
    procedural::pattern as procedural_pattern,
    render::{mask_combine, texture_combine},
    rng::hash2,
    tile::{Mips, PatternImage},
};
use photocraft_scene::brush::{BrushPattern, BrushTip, StrokeBrush};
use photocraft_scene::{Double, Stroke, Viewport, coordinates};
#[cfg(not(target_arch = "wasm32"))]
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

// ---------------------------------------------------------------------------
// Cached prepared tips & textures
// ---------------------------------------------------------------------------

pub(super) struct PaddedMipLevel {
    pub(super) w: usize,
    pub(super) h: usize,
    pub(super) pw: usize,
    pub(super) data: Vec<f32>,
    pub(super) pfx_min: f32,
    pub(super) pfx_max: f32,
    pub(super) pfy_min: f32,
    pub(super) pfy_max: f32,
}

pub(super) struct PaddedMips {
    pub(super) levels: Vec<PaddedMipLevel>,
}

impl PaddedMips {
    pub(super) fn from_mips(mips: &Mips) -> Self {
        let (w0, h0) = mips.levels.first().map_or((1, 1), |(w, h, _)| ((*w).max(1), (*h).max(1)));
        let tw = w0 as f32;
        let th = h0 as f32;
        let mut levels = Vec::with_capacity(mips.levels.len());
        for (w, h, src) in &mips.levels {
            let w = *w;
            let h = *h;
            let pw = w.saturating_add(2);
            let ph = h.saturating_add(2);
            let mut data = vec![0.0f32; pw.saturating_mul(ph)];
            let mut nz_x0 = w;
            let mut nz_x1 = 0usize;
            let mut nz_y0 = h;
            let mut nz_y1 = 0usize;
            let mut any_nz = false;
            for y in 0..h {
                let src_row = y.saturating_mul(w);
                let dst_row = (y + 1).saturating_mul(pw);
                for x in 0..w {
                    let v = src.get(src_row + x).copied().unwrap_or(0.0);
                    if let Some(slot) = data.get_mut(dst_row + x + 1) {
                        *slot = v;
                    }
                    if v > 0.0 {
                        any_nz = true;
                        nz_x0 = nz_x0.min(x);
                        nz_x1 = nz_x1.max(x);
                        nz_y0 = nz_y0.min(y);
                        nz_y1 = nz_y1.max(y);
                    }
                }
            }
            let (pfx_min, pfx_max, pfy_min, pfy_max) = if !any_nz || w == 0 || h == 0 {
                (1.0, 0.0, 1.0, 0.0)
            } else {
                let wf = w as f32;
                let hf = h as f32;
                let txp_min_pfx = (-1.0 / tw) * wf + 0.5;
                let txp_max_pfx = (1.0 + 1.0 / tw) * wf + 0.5;
                let typ_min_pfy = (-1.0 / th) * hf + 0.5;
                let typ_max_pfy = (1.0 + 1.0 / th) * hf + 0.5;
                let pfx_min = txp_min_pfx.max(nz_x0 as f32).max(0.0);
                let pfx_max = txp_max_pfx.min((nz_x1 + 2) as f32).min((w + 1) as f32 - 1e-5);
                let pfy_min = typ_min_pfy.max(nz_y0 as f32).max(0.0);
                let pfy_max = typ_max_pfy.min((nz_y1 + 2) as f32).min((h + 1) as f32 - 1e-5);
                (pfx_min, pfx_max, pfy_min, pfy_max)
            };
            levels.push(PaddedMipLevel { w, h, pw, data, pfx_min, pfx_max, pfy_min, pfy_max });
        }
        Self { levels }
    }
}

pub(super) struct PreparedAssets {
    pub(super) tip: Option<Arc<Mips>>,
    pub(super) tip_padded: Option<Arc<PaddedMips>>,
    pub(super) dual_tip: Option<Arc<Mips>>,
    pub(super) dual_tip_padded: Option<Arc<PaddedMips>>,
    pub(super) texture: Option<Arc<PatternImage>>,
}

pub(super) fn hash_tip(h: &mut blake3::Hasher, tip: &BrushTip) {
    match tip {
        BrushTip::Round => {
            h.update(&[0]);
        }
        BrushTip::Procedural { style, size, seed, param } => {
            h.update(&[1, *style as u8]);
            h.update(&size.to_le_bytes());
            h.update(&seed.to_le_bytes());
            h.update(&param.to_le_bytes());
        }
        BrushTip::Sampled { width, height, png_b64 } => {
            h.update(&[2]);
            h.update(&width.to_le_bytes());
            h.update(&height.to_le_bytes());
            h.update(&(png_b64.len() as u64).to_le_bytes());
            h.update(png_b64.as_bytes());
        }
    }
}

pub(super) fn hash_pattern(h: &mut blake3::Hasher, pattern: &BrushPattern) {
    match pattern {
        BrushPattern::Procedural { style, size, seed } => {
            h.update(&[1, *style as u8]);
            h.update(&size.to_le_bytes());
            h.update(&seed.to_le_bytes());
        }
        BrushPattern::Tile { width, height, png_b64 } => {
            h.update(&[2]);
            h.update(&width.to_le_bytes());
            h.update(&height.to_le_bytes());
            h.update(&(png_b64.len() as u64).to_le_bytes());
            h.update(png_b64.as_bytes());
        }
    }
}

fn asset_cache_key(brush: &StrokeBrush) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    hash_tip(&mut h, &brush.tip);
    h.update(&[0xff]);
    if let Some(dual) = &brush.dual_brush {
        hash_tip(&mut h, &dual.tip);
    }
    h.update(&[0xfe]);
    if let Some(tx) = &brush.texture {
        hash_pattern(&mut h, &tx.pattern);
        h.update(&[u8::from(tx.invert)]);
        h.update(&tx.brightness.to_bits().to_le_bytes());
        h.update(&tx.contrast.to_bits().to_le_bytes());
    }
    *h.finalize().as_bytes()
}

type AssetCacheEntry = ([u8; 32], Arc<PreparedAssets>);

pub(super) fn prepare_assets(brush: &StrokeBrush) -> Result<Arc<PreparedAssets>> {
    if matches!(brush.tip, BrushTip::Round) && brush.dual_brush.is_none() && brush.texture.is_none() {
        static EMPTY: OnceLock<Arc<PreparedAssets>> = OnceLock::new();
        return Ok(Arc::clone(
            EMPTY.get_or_init(|| Arc::new(PreparedAssets { tip: None, tip_padded: None, dual_tip: None, dual_tip_padded: None, texture: None })),
        ));
    }
    static CACHE: OnceLock<Mutex<Vec<AssetCacheEntry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    let key = asset_cache_key(brush);
    {
        let mut guard = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
            let entry = guard.remove(pos);
            let value = Arc::clone(&entry.1);
            guard.push(entry);
            return Ok(value);
        }
    }
    let tip = match &brush.tip {
        BrushTip::Round => None,
        BrushTip::Procedural { style, size, seed, param } => Some(Arc::new(Mips::new(&generate_procedural_tip(*style, *size, *seed, *param)))),
        BrushTip::Sampled { width, height, png_b64 } => Some(Arc::new(Mips::new(&decode_gray_tile_png(*width, *height, png_b64)?))),
    };
    let tip_padded = tip.as_deref().map(|m| Arc::new(PaddedMips::from_mips(m)));
    let dual_tip = match brush.dual_brush.as_deref().map(|d| &d.tip) {
        None | Some(BrushTip::Round) => None,
        Some(BrushTip::Procedural { style, size, seed, param }) => Some(Arc::new(Mips::new(&generate_procedural_tip(*style, *size, *seed, *param)))),
        Some(BrushTip::Sampled { width, height, png_b64 }) => Some(Arc::new(Mips::new(&decode_gray_tile_png(*width, *height, png_b64)?))),
    };
    let dual_tip_padded = dual_tip.as_deref().map(|m| Arc::new(PaddedMips::from_mips(m)));
    let texture = match &brush.texture {
        None => None,
        Some(tx) => {
            let mut img = match &tx.pattern {
                BrushPattern::Procedural { style, size, seed } => procedural_pattern(pattern_style_to_paint(*style), *size, *seed),
                BrushPattern::Tile { width, height, png_b64 } => {
                    let g = decode_gray_tile_png(*width, *height, png_b64)?;
                    PatternImage { width: g.width as usize, height: g.height as usize, data: g.to_f32() }
                }
            };
            let paint_tx =
                photocraft_paint::Texture { enabled: true, invert: tx.invert, brightness: tx.brightness, contrast: tx.contrast, ..Default::default() };
            for v in &mut img.data {
                *v = paint_tx.level(*v);
            }
            Some(Arc::new(img))
        }
    };
    let prepared = Arc::new(PreparedAssets { tip, tip_padded, dual_tip, dual_tip_padded, texture });
    {
        let mut guard = cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= 64 {
            guard.remove(0);
        }
        guard.push((key, Arc::clone(&prepared)));
    }
    Ok(prepared)
}

// ---------------------------------------------------------------------------
// Multi-scale tip math & texture sampling
// ---------------------------------------------------------------------------

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn wet_factor(rn: f32) -> f32 {
    0.5 + 0.5 * smoothstep(0.5, 1.0, rn)
}

#[inline]
fn soft_exp(u: f32) -> f32 {
    let mut g = (1.0 - u / 64.0).clamp(0.0, 1.0);
    for _ in 0..6 {
        g *= g;
    }
    g
}

#[derive(Clone, Copy)]
pub(super) struct ScaledTipProfile {
    pub(super) core: f32,
    pub(super) shoulder: f32,
    pub(super) reach: f32,
}

impl ScaledTipProfile {
    #[inline]
    pub(super) fn new(radius: f32, hardness: f32, phys_per_brush: f32) -> Self {
        let h = if hardness.is_nan() { 0.0 } else { hardness.clamp(0.0, 1.0) } * 10.0;
        let i = (h.floor() as usize).min(9);
        let t = h - i as f32;
        let a = TIP_SHAPE.get(i).copied().unwrap_or((0.0, 0.664));
        let b = TIP_SHAPE.get(i + 1).copied().unwrap_or((1.0, 0.0));
        let (r0, s) = (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        let radius = if radius.is_finite() { radius.max(0.0) } else { 0.0 };
        // At 1:1 scale (phys_per_brush == 1.0), identical to `photocraft_paint::tip_shape`.
        // When zoomed in (phys_per_brush > 1.0), keep the hard AA edge crisp (~1.2 physical px)
        // while preserving soft Gaussian shoulders (`s * radius`) in brush-space.
        let zoom_in = phys_per_brush.max(1.0);
        let edge = (TIP_EDGE_PX / zoom_in).min(0.3 * radius).max(0.25 / zoom_in);
        let core = (r0 * radius).min(radius - edge).max(0.0);
        let shoulder = (s * radius).max(edge).max(1e-4 / zoom_in);
        Self { core, shoulder, reach: core + 2.6 * shoulder }
    }

    #[inline]
    fn falloff(self, d: f32) -> f32 {
        if d <= self.core {
            return 1.0;
        }
        let x = (d - self.core) / self.shoulder;
        soft_exp(x * x)
    }

    #[inline]
    fn coverage(self, d: f32, slack_brush: f32) -> f32 {
        if d.is_nan() || d >= self.reach + slack_brush {
            return 0.0;
        }
        self.falloff(d)
    }
}

#[inline]
pub(super) fn sample_texture(pattern: &PatternImage, scale: f32, bx: f64, by: f64) -> f32 {
    let s = f64::from(scale.max(0.01));
    let wf = pattern.width as f64;
    let hf = pattern.height as f64;
    if pattern.width == 0 || pattern.height == 0 {
        return 1.0;
    }
    let fx = (bx / s - 0.5).rem_euclid(wf);
    let fy = (by / s - 0.5).rem_euclid(hf);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = ((fx - x0) as f32, (fy - y0) as f32);
    let w = pattern.width;
    let h = pattern.height;
    let ux0 = (x0 as usize) % w;
    let uy0 = (y0 as usize) % h;
    let ux1 = if ux0 + 1 == w { 0 } else { ux0 + 1 };
    let uy1 = if uy0 + 1 == h { 0 } else { uy0 + 1 };
    let row0 = uy0 * w;
    let row1 = uy1 * w;
    let p00 = pattern.data.get(row0 + ux0).copied().unwrap_or(1.0);
    let p10 = pattern.data.get(row0 + ux1).copied().unwrap_or(1.0);
    let p01 = pattern.data.get(row1 + ux0).copied().unwrap_or(1.0);
    let p11 = pattern.data.get(row1 + ux1).copied().unwrap_or(1.0);
    let a = p00 + (p10 - p00) * tx;
    let b = p01 + (p11 - p01) * tx;
    a + (b - a) * ty
}

// ---------------------------------------------------------------------------
// Exact viewport <-> canonical brush-space transform
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(super) struct BrushTransform {
    pub(super) phys_w: u32,
    pub(super) phys_h: u32,
    /// Camera center expressed in canonical brush-space (106-bit precision).
    pub(super) cam_bx: Double,
    pub(super) cam_by: Double,
    /// Physical pixels per 1 brush-space unit along X and Y.
    phys_per_brush_x: f64,
    phys_per_brush_y: f64,
    /// Brush-space units per 1 physical pixel along X and Y.
    pub(super) brush_per_phys_x: f64,
    pub(super) brush_per_phys_y: f64,
    /// Effective isotropic physical pixels per brush unit (for mip level & AA edge).
    pub(super) phys_per_brush: f32,
    /// Exact 106-bit region-aligned brush-space coordinate at the viewport center
    /// (`cam_bx + p0 * brush_per_local`), preserving each pattern's exact native period
    /// and noise/dissolve grid alignment across all 12 depths without arbitrary wrapping.
    tex_base_bx: Double,
    tex_base_by: Double,
}

impl BrushTransform {
    pub(super) fn new(stroke: &Stroke, brush: &StrokeBrush, view: &Viewport, density: f32) -> Result<Self> {
        Self::new_inner(stroke, brush, view, density, false)
    }

    pub(super) fn new_overview(stroke: &Stroke, brush: &StrokeBrush, view: &Viewport, density: f32) -> Result<Self> {
        Self::new_inner(stroke, brush, view, density, true)
    }

    fn new_inner(stroke: &Stroke, brush: &StrokeBrush, view: &Viewport, density: f32, allow_overview: bool) -> Result<Self> {
        let p0 = *stroke.points.first().ok_or_else(|| err("Brush stroke has no points"))?;
        let phys_w = (f64::from(view.width) * f64::from(density)).ceil() as u32;
        let phys_h = (f64::from(view.height) * f64::from(density)).ceil() as u32;
        if phys_w == 0 || phys_h == 0 {
            return Err(err("Empty viewport"));
        }
        let p0_world = coordinates::point(&stroke.anchor, p0).map_err(|e| err(e.to_string()))?;
        let cam_world = if allow_overview {
            coordinates::center_overview(&view.camera).map_err(|e| err(e.to_string()))?
        } else {
            coordinates::center(&view.camera).map_err(|e| err(e.to_string()))?
        };
        let anchor_unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
        let ratio = if allow_overview {
            coordinates::scale_ratio_overview(stroke.anchor.depth, &view.camera).map_err(|e| err(e.to_string()))?
        } else {
            coordinates::scale_ratio(stroke.anchor.depth, &view.camera).map_err(|e| err(e.to_string()))?
        };
        let brush_per_local = f64::from(brush.authored_size) / stroke.width;
        let local_per_brush = stroke.width / f64::from(brush.authored_size);
        let scale_x = f64::from(phys_w) / f64::from(view.width);
        let scale_y = f64::from(phys_h) / f64::from(view.height);
        let phys_per_brush_x = ratio * local_per_brush * scale_x;
        let phys_per_brush_y = ratio * local_per_brush * scale_y;
        if !phys_per_brush_x.is_finite() || !phys_per_brush_y.is_finite() || phys_per_brush_x <= 0.0 || phys_per_brush_y <= 0.0 {
            return Err(err("Non-finite brush view scale"));
        }
        let inv_unit = Double::scalar(brush_per_local).div(Double::integer(anchor_unit));
        let cam_bx = Double::integer(cam_world.x.0 - p0_world.x.0).mul(inv_unit);
        let cam_by = Double::integer(cam_world.y.0 - p0_world.y.0).mul(inv_unit);
        let tex_base_bx = cam_bx.add(Double::scalar(p0[0]).mul(Double::scalar(brush_per_local)));
        let tex_base_by = cam_by.add(Double::scalar(p0[1]).mul(Double::scalar(brush_per_local)));
        Ok(Self {
            phys_w,
            phys_h,
            cam_bx,
            cam_by,
            phys_per_brush_x,
            phys_per_brush_y,
            brush_per_phys_x: 1.0 / phys_per_brush_x,
            brush_per_phys_y: 1.0 / phys_per_brush_y,
            phys_per_brush: phys_per_brush_x.min(phys_per_brush_y) as f32,
            tex_base_bx,
            tex_base_by,
        })
    }

    /// Exact 106-bit transform mapping canonical brush-space onto a `260×260`
    /// (`TILE_PHYSICAL`) world-space LOD tile (`[-2, 258) × [-2, 258)`).
    pub(super) fn for_world_tile(stroke: &Stroke, brush: &StrokeBrush, tile: photocraft_scene::spatial::TileKey) -> Result<Option<Self>> {
        use photocraft_scene::spatial::{TILE_PHYSICAL, pixel_ticks};
        let p0 = *stroke.points.first().ok_or_else(|| err("Brush stroke has no points"))?;
        let p0_world = coordinates::point(&stroke.anchor, p0).map_err(|e| err(e.to_string()))?;
        let anchor_unit = coordinates::local_unit(stroke.anchor.depth).map_err(|e| err(e.to_string()))?;
        let pt = pixel_ticks(tile.lod);
        let center_ticks = tile.center_ticks();
        let brush_per_local = f64::from(brush.authored_size) / stroke.width;
        let local_per_brush = stroke.width / f64::from(brush.authored_size);
        let phys_per_brush_d = Double::integer(anchor_unit).div(Double::integer(pt)).mul(Double::scalar(local_per_brush));
        let phys_per_brush = phys_per_brush_d.value();
        if !phys_per_brush.is_finite() || phys_per_brush <= 1e-12 {
            return Ok(None);
        }
        let brush_per_phys = 1.0 / phys_per_brush;
        if !brush_per_phys.is_finite() {
            return Ok(None);
        }
        let inv_unit = Double::scalar(brush_per_local).div(Double::integer(anchor_unit));
        let cam_bx = Double::integer(center_ticks[0] - p0_world.x.0).mul(inv_unit);
        let cam_by = Double::integer(center_ticks[1] - p0_world.y.0).mul(inv_unit);
        let tex_base_bx = cam_bx.add(Double::scalar(p0[0]).mul(Double::scalar(brush_per_local)));
        let tex_base_by = cam_by.add(Double::scalar(p0[1]).mul(Double::scalar(brush_per_local)));
        Ok(Some(Self {
            phys_w: TILE_PHYSICAL,
            phys_h: TILE_PHYSICAL,
            cam_bx,
            cam_by,
            phys_per_brush_x: phys_per_brush,
            phys_per_brush_y: phys_per_brush,
            brush_per_phys_x: brush_per_phys,
            brush_per_phys_y: brush_per_phys,
            phys_per_brush: phys_per_brush as f32,
            tex_base_bx,
            tex_base_by,
        }))
    }

    /// Outward-padded brush-space AABB `[min_x, min_y, max_x, max_y]` covered by this transform.
    pub(super) fn brush_bounds(&self) -> [f64; 4] {
        let half_w = (f64::from(self.phys_w) * 0.5 + 2.0) * self.brush_per_phys_x;
        let half_h = (f64::from(self.phys_h) * 0.5 + 2.0) * self.brush_per_phys_y;
        let cx = self.cam_bx.value();
        let cy = self.cam_by.value();
        [cx - half_w, cy - half_h, cx + half_w, cy + half_h]
    }

    /// Conservative brush-space query rect `[min_x, min_y, max_x, max_y]` for culling
    /// cached zoom-independent dab/chunk AABBs.
    ///
    /// Expands the physical viewport/tile rect by the transform-dependent pixel margin
    /// (`2 * max(brush_per_phys_x, brush_per_phys_y)`) plus 106-bit `Double -> f64` ULP slack
    /// so every dab for which `prepare_dab` would return `Some(_)` is guaranteed to intersect.
    /// Returns `None` on non-invertible, zero-scale, or non-finite edge cases so callers fall
    /// back cleanly to scanning all chunks without dropping pixels.
    pub(super) fn query_brush_rect(&self) -> Option<[f64; 4]> {
        if self.phys_w == 0 || self.phys_h == 0 {
            return None;
        }
        if !self.phys_per_brush_x.is_finite()
            || !self.phys_per_brush_y.is_finite()
            || self.phys_per_brush_x <= 0.0
            || self.phys_per_brush_y <= 0.0
            || !self.brush_per_phys_x.is_finite()
            || !self.brush_per_phys_y.is_finite()
            || self.brush_per_phys_x <= 0.0
            || self.brush_per_phys_y <= 0.0
        {
            return None;
        }
        let cx = self.cam_bx.value();
        let cy = self.cam_by.value();
        if !cx.is_finite() || !cy.is_finite() || !self.cam_bx.lo.is_finite() || !self.cam_by.lo.is_finite() {
            return None;
        }
        let max_bpp = self.brush_per_phys_x.max(self.brush_per_phys_y);
        let ulp_x = self.cam_bx.lo.abs() + cx.abs() * 1e-14;
        let ulp_y = self.cam_by.lo.abs() + cy.abs() * 1e-14;
        let half_w = f64::from(self.phys_w) * 0.5 * self.brush_per_phys_x + 2.0 * max_bpp + ulp_x;
        let half_h = f64::from(self.phys_h) * 0.5 * self.brush_per_phys_y + 2.0 * max_bpp + ulp_y;
        let min_x = cx - half_w;
        let max_x = cx + half_w;
        let min_y = cy - half_h;
        let max_y = cy + half_h;
        if !min_x.is_finite() || !max_x.is_finite() || !min_y.is_finite() || !max_y.is_finite() || min_x > max_x || min_y > max_y {
            return None;
        }
        Some([min_x, min_y, max_x, max_y])
    }

    #[cfg(test)]
    pub(super) fn with_test_scale(mut self, phys_w: u32, phys_per_brush_x: f64, brush_per_phys_x: f64, cam_bx: Double) -> Self {
        self.phys_w = phys_w;
        self.phys_per_brush_x = phys_per_brush_x;
        self.brush_per_phys_x = brush_per_phys_x;
        self.cam_bx = cam_bx;
        self
    }

    /// Exact pattern-period-wrapped brush coordinates `(bx0, by0)` at tile pixel `(x0, y0)`.
    pub(super) fn tile_tex_origin(&self, x0: u32, y0: u32, pat: &PatternImage, scale: f32) -> (f64, f64) {
        let half_w = f64::from(self.phys_w) * 0.5;
        let half_h = f64::from(self.phys_h) * 0.5;
        let s = Double::scalar(f64::from(scale.max(0.01)));
        let period_x = Double::scalar(pat.width as f64).mul(s);
        let period_y = Double::scalar(pat.height as f64).mul(s);
        let bx = self.tex_base_bx.add(Double::scalar((f64::from(x0) + 0.5 - half_w) * self.brush_per_phys_x));
        let by = self.tex_base_by.add(Double::scalar((f64::from(y0) + 0.5 - half_h) * self.brush_per_phys_y));
        (bx.rem_euclid_period(period_x), by.rem_euclid_period(period_y))
    }

    /// Exact `i32`-wrapped hash cell origin `(hx0, fx0, hy0, fy0)` at tile pixel `(x0, y0)`.
    pub(super) fn tile_hash_origin(&self, x0: u32, y0: u32) -> (i32, f64, i32, f64) {
        let half_w = f64::from(self.phys_w) * 0.5;
        let half_h = f64::from(self.phys_h) * 0.5;
        let bx = self.tex_base_bx.add(Double::scalar((f64::from(x0) + 0.5 - half_w) * self.brush_per_phys_x));
        let by = self.tex_base_by.add(Double::scalar((f64::from(y0) + 0.5 - half_h) * self.brush_per_phys_y));
        let (hx0, fx0) = bx.wrap_i32_cell();
        let (hy0, fy0) = by.wrap_i32_cell();
        (hx0, fx0, hy0, fy0)
    }

    #[inline]
    pub(super) fn hash_cell_x(&self, base_cell: i32, base_frac: f64, step: u32, abs_px: u32) -> i32 {
        let off = base_frac + f64::from(step) * self.brush_per_phys_x;
        if off.abs() < 2_147_483_648.0 {
            base_cell.wrapping_add(off.floor() as i64 as i32)
        } else {
            let half_w = f64::from(self.phys_w) * 0.5;
            self.tex_base_bx.add(Double::scalar((f64::from(abs_px) + 0.5 - half_w) * self.brush_per_phys_x)).wrap_i32_cell().0
        }
    }

    #[inline]
    pub(super) fn hash_cell_y(&self, base_cell: i32, base_frac: f64, step: u32, abs_py: u32) -> i32 {
        let off = base_frac + f64::from(step) * self.brush_per_phys_y;
        if off.abs() < 2_147_483_648.0 {
            base_cell.wrapping_add(off.floor() as i64 as i32)
        } else {
            let half_h = f64::from(self.phys_h) * 0.5;
            self.tex_base_by.add(Double::scalar((f64::from(abs_py) + 0.5 - half_h) * self.brush_per_phys_y)).wrap_i32_cell().0
        }
    }

    /// Project a canonical brush-space box `[cx - reach_x, cx + reach_x] × [cy - reach_y, cy + reach_y]`
    /// to clamped physical viewport pixel bounds `[x0, y0, x1, y1)`.
    pub(super) fn clip_dab_rect_xy(&self, cx: f64, cy: f64, reach_x: f64, reach_y: f64) -> Option<(u32, u32, u32, u32)> {
        let half_w = f64::from(self.phys_w) * 0.5;
        let half_h = f64::from(self.phys_h) * 0.5;
        let rel_x = Double::scalar(cx).sub(self.cam_bx);
        let rel_y = Double::scalar(cy).sub(self.cam_by);
        let sx_min = rel_x.sub(Double::scalar(reach_x)).mul(Double::scalar(self.phys_per_brush_x)).value() + half_w;
        let sx_max = rel_x.add(Double::scalar(reach_x)).mul(Double::scalar(self.phys_per_brush_x)).value() + half_w;
        let sy_min = rel_y.sub(Double::scalar(reach_y)).mul(Double::scalar(self.phys_per_brush_y)).value() + half_h;
        let sy_max = rel_y.add(Double::scalar(reach_y)).mul(Double::scalar(self.phys_per_brush_y)).value() + half_h;
        if sx_max <= 0.0 || sy_max <= 0.0 || sx_min >= f64::from(self.phys_w) || sy_min >= f64::from(self.phys_h) {
            return None;
        }
        let x0 = (sx_min.floor() - 1.0).clamp(0.0, f64::from(self.phys_w)) as u32;
        let x1 = (sx_max.ceil() + 1.0).clamp(0.0, f64::from(self.phys_w)) as u32;
        let y0 = (sy_min.floor() - 1.0).clamp(0.0, f64::from(self.phys_h)) as u32;
        let y1 = (sy_max.ceil() + 1.0).clamp(0.0, f64::from(self.phys_h)) as u32;
        (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
    }

    pub(super) fn clip_dab_rect(&self, cx: f64, cy: f64, reach_brush: f64) -> Option<(u32, u32, u32, u32)> {
        self.clip_dab_rect_xy(cx, cy, reach_brush, reach_brush)
    }

    /// Map a canonical brush-space point to logical viewport screen coordinates (for smoothing string).
    pub(super) fn brush_to_logical(&self, bx: f64, by: f64, view: &Viewport) -> [f64; 2] {
        let half_w = f64::from(self.phys_w) * 0.5;
        let half_h = f64::from(self.phys_h) * 0.5;
        let px = Double::scalar(bx).sub(self.cam_bx).mul(Double::scalar(self.phys_per_brush_x)).value() + half_w;
        let py = Double::scalar(by).sub(self.cam_by).mul(Double::scalar(self.phys_per_brush_y)).value() + half_h;
        [px * f64::from(view.width) / f64::from(self.phys_w), py * f64::from(view.height) / f64::from(self.phys_h)]
    }
}

// ---------------------------------------------------------------------------
// Sparse-tiled viewport stroke accumulation
// ---------------------------------------------------------------------------

const TILE_PIXELS: usize = (WORLD_BRUSH_TILE * WORLD_BRUSH_TILE) as usize;
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_SAMPLE_THRESHOLD: u64 = 131_072;
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_TILE_THRESHOLD: usize = 4;

#[derive(Clone)]
pub(super) struct AccumTile {
    pub(super) cov: Vec<f32>,
    depth: Vec<f32>,
    col: Vec<[f32; 4]>,
    dual: Vec<f32>,
    /// True while every pixel in this 64×64 sub-tile shares identical `(u_cov, u_depth, u_dual, u_col)`.
    /// Eliminates 4,096× per-pixel loops and heap allocations for giant deep-zoom ancestor dabs.
    uniform: bool,
    u_cov: f32,
    u_depth: f32,
    u_dual: f32,
    u_col: [f32; 4],
    /// Exact lower bound on `cov` across all active pixels in this tile.
    /// Used exclusively when `!wet && !dual && !per_dab_color` (strict 0/255 equivalence).
    pub(super) min_cov: f32,
    touched: bool,
}

impl AccumTile {
    pub(super) fn new(_wet: bool, _per_dab_color: bool, _has_dual: bool) -> Self {
        Self {
            cov: Vec::new(),
            depth: Vec::new(),
            col: Vec::new(),
            dual: Vec::new(),
            uniform: true,
            u_cov: 0.0,
            u_depth: 0.0,
            u_dual: 0.0,
            u_col: [0.0; 4],
            min_cov: 0.0,
            touched: false,
        }
    }

    #[cfg(test)]
    pub(super) fn new_dense(wet: bool, per_dab_color: bool, has_dual: bool) -> Self {
        let mut t = Self::new(wet, per_dab_color, has_dual);
        t.materialize_dense(wet, per_dab_color, has_dual);
        t
    }

    fn materialize_dense(&mut self, wet: bool, per_dab_color: bool, has_dual: bool) {
        if !self.uniform {
            return;
        }
        self.cov = vec![self.u_cov; TILE_PIXELS];
        self.depth = if wet { vec![self.u_depth; TILE_PIXELS] } else { Vec::new() };
        self.col = if per_dab_color { vec![self.u_col; TILE_PIXELS] } else { Vec::new() };
        self.dual = if has_dual { vec![self.u_dual; TILE_PIXELS] } else { Vec::new() };
        self.uniform = false;
    }
}

/// One finalized 64×64 viewport tile of a rasterized brush stroke.
#[derive(Clone, Debug)]
pub struct BrushTile {
    pub x0: u32,
    pub y0: u32,
    pub width: u32,
    pub height: u32,
    /// When `Some((px, mask))`, every pixel in `0..height × 0..width` has constant `px` and `mask`,
    /// and `pixels` / `mask` vectors remain empty (zero heap allocation for uniform deep-zoom tiles).
    pub uniform_pixel: Option<([f32; 4], f32)>,
    /// Always `64 * 64` entries in row-major order when `uniform_pixel` is `None`.
    /// When `direct_premul`: premultiplied RGBA `[r*a, g*a, b*a, a]` (or `[0, 0, 0, k]` for erase).
    /// Otherwise (non-Normal blend modes): straight RGBA `[r, g, b, src_a]` paired with `mask`.
    pub pixels: Vec<[f32; 4]>,
    pub mask: Vec<f32>,
}

impl BrushTile {
    /// Convert this direct-premultiplied tile into `64 * 64 * 4` RGBA8 bytes (256-byte rows,
    /// ready for `wgpu` `copy_buffer_to_texture` with zero padding overhead!).
    pub fn to_premul_rgba8_padded(&self, aliased: bool) -> Vec<u8> {
        let mut out = vec![0u8; TILE_PIXELS * 4];
        let stride = WORLD_BRUSH_TILE as usize;
        let w = (self.width as usize).min(stride);
        let h = (self.height as usize).min(stride);
        if let Some((px_val, _)) = self.uniform_pixel {
            if px_val[3] <= 0.0 {
                return out;
            }
            for (ly, dst_row) in out.chunks_exact_mut(stride * 4).take(h).enumerate() {
                let py = (self.y0 as usize + ly) as i32;
                let dst_chunks = dst_row.as_chunks_mut::<4>().0.iter_mut().take(w);
                if aliased {
                    let a = (px_val[3].clamp(0.0, 1.0) * 255.0).round() as u8;
                    let r = ((px_val[0].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    let g = ((px_val[1].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    let b = ((px_val[2].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    for slot in dst_chunks {
                        *slot = [r, g, b, a];
                    }
                } else {
                    for (lx, slot) in dst_chunks.enumerate() {
                        let px = (self.x0 as usize + lx) as i32;
                        let d = (hash2(px, py, DITHER_SALT) - 0.5) / 255.0;
                        let a = ((px_val[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8;
                        slot[0] = (((px_val[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                        slot[1] = (((px_val[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                        slot[2] = (((px_val[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                        slot[3] = a;
                    }
                }
            }
            return out;
        }
        for (ly, (src_row, dst_row)) in self.pixels.chunks_exact(stride).zip(out.chunks_exact_mut(stride * 4)).take(h).enumerate() {
            let py = (self.y0 as usize + ly) as i32;
            let src_slice = src_row.get(..w).unwrap_or_default();
            let dst_chunks = dst_row.as_chunks_mut::<4>().0.iter_mut().take(w);
            if aliased {
                for (px_val, slot) in src_slice.iter().zip(dst_chunks) {
                    if px_val[3] <= 0.0 {
                        continue;
                    }
                    let a = (px_val[3].clamp(0.0, 1.0) * 255.0).round() as u8;
                    slot[0] = ((px_val[0].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    slot[1] = ((px_val[1].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    slot[2] = ((px_val[2].clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    slot[3] = a;
                }
            } else {
                for (lx, (px_val, slot)) in src_slice.iter().zip(dst_chunks).enumerate() {
                    if px_val[3] <= 0.0 {
                        continue;
                    }
                    let px = (self.x0 as usize + lx) as i32;
                    let d = (hash2(px, py, DITHER_SALT) - 0.5) / 255.0;
                    let a = ((px_val[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8;
                    slot[0] = (((px_val[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    slot[1] = (((px_val[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    slot[2] = (((px_val[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
                    slot[3] = a;
                }
            }
        }
        out
    }
}

/// Finalized sparse-tiled output of rasterizing one shared-canvas brush stroke.
#[derive(Clone, Debug)]
pub struct RasterizedBrushStroke {
    pub mode: BlendMode,
    pub behind: bool,
    pub erase: bool,
    pub aliased: bool,
    pub phys_w: u32,
    pub phys_h: u32,
    pub tiles: Vec<BrushTile>,
}

impl RasterizedBrushStroke {
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }
    /// True when the stroke can be composited directly onto the premultiplied device
    /// scratch surface via hardware blend states (`SrcOver`, `DstOver`, or `Erase`).
    pub fn is_direct_premul(&self) -> bool {
        self.erase || self.behind || matches!(self.mode, BlendMode::Normal | BlendMode::Dissolve)
    }
}

pub(super) struct StrokeRenderCtx {
    pub(super) brush: StrokeBrush,
    color: [f32; 4],
    pub(super) erase: bool,
    pub(super) assets: Arc<PreparedAssets>,
    pub(super) xf: BrushTransform,
    pub(super) per_dab_color: bool,
    pub(super) wet: bool,
    pub(super) has_dual: bool,
    /// Per-stroke quantized `(angle, radius, roundness, flips)` affine slice cache for dense
    /// small sampled-tip strokes (`r_phys <= 8 px` or `spacing < 0.15`), avoiding repeated
    /// trig/mip-level/bbox calculations across consecutive dabs.
    sampled_slice_cache: Mutex<SampledSliceCache>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SampledSliceKey {
    dual: bool,
    level: usize,
    angle_bin: i32,
    r_bin: u32,
    ro_bin: u32,
    flips: u8,
}

#[derive(Clone, Copy)]
pub(super) struct SampledSliceParams {
    pub(super) cs: f32,
    pub(super) sn: f32,
    pub(super) dx_c: f64,
    pub(super) dy_c: f64,
    pub(super) half_bx: f64,
    pub(super) half_by: f64,
    sx: f64,
    sy: f64,
    dfx_dx: f64,
    dfy_dx: f64,
    dfx_dy: f64,
    dfy_dy: f64,
    mw: usize,
    mh: usize,
}

#[derive(Default)]
struct SampledSliceCache {
    last: Option<(SampledSliceKey, SampledSliceParams)>,
    entries: BTreeMap<SampledSliceKey, SampledSliceParams>,
}

impl StrokeRenderCtx {
    pub(super) fn new(stroke: &Stroke, brush: &StrokeBrush, assets: Arc<PreparedAssets>, xf: BrushTransform) -> Self {
        Self {
            brush: brush.clone(),
            // Opacity lives exclusively on `brush.opacity`; `stroke.color.rgba[3]` may carry a
            // summary opacity value for metadata/thumbnails and must never multiply opacity twice.
            color: [stroke.color.rgba[0], stroke.color.rgba[1], stroke.color.rgba[2], 1.0],
            erase: stroke.erase,
            assets,
            xf,
            per_dab_color: brush.color_dynamics.is_some() && !stroke.erase,
            wet: brush.wet_edges,
            has_dual: brush.dual_brush.is_some(),
            sampled_slice_cache: Mutex::new(SampledSliceCache::default()),
        }
    }

    pub(super) fn dab_reach_brush(&self, d: &Dab, dual: bool) -> f64 {
        dab_reach_brush_params(&self.brush, &self.assets, d, dual, self.xf.phys_per_brush, self.xf.brush_per_phys_x.max(self.xf.brush_per_phys_y))
    }

    pub(super) fn prepare_dab(&self, d: &Dab, dual: bool) -> Option<PreparedDab> {
        if !d.center.x.is_finite() || !d.center.y.is_finite() || !d.radius.is_finite() || d.radius <= 0.0 || !d.angle.is_finite() || !d.roundness.is_finite() {
            return None;
        }
        let b = &self.brush;
        let aliased = b.aliased && !dual;
        let (cx, cy) = if aliased {
            let (gx, gy) = grid_center(d.center.x, d.center.y, 2.0 * d.radius);
            (f64::from(gx), f64::from(gy))
        } else {
            (d.center.x, d.center.y)
        };
        let (hardness, has_mips) = if dual {
            (b.dual_brush.as_deref().map_or(1.0, |db| db.hardness), self.assets.dual_tip.is_some())
        } else {
            (b.hardness, self.assets.tip.is_some())
        };
        let wet = b.wet_edges && !dual;
        let noise = b.noise && !dual;
        let tex_tip = !dual && b.texture.as_ref().is_some_and(|tx| tx.each_tip) && self.assets.texture.is_some();
        let tex_scale = b.texture.as_ref().map_or(1.0, |tx| tx.scale);
        let tex_mode = b.texture.as_ref().map_or(MaskMode::Multiply, |tx| mask_mode_to_paint(tx.mode));

        let (fx, fy) = (if d.flip_x { -1.0f32 } else { 1.0f32 }, if d.flip_y { -1.0f32 } else { 1.0f32 });
        let proj = (!dual && d.proj_scale < 0.999).then(|| {
            let (ps, pc) = d.proj_angle.sin_cos();
            (pc, ps, 1.0 / d.proj_scale.max(0.05) - 1.0)
        });
        let r = d.radius;
        let ro = d.roundness.max(0.5 / r).min(1.0);
        let rm_true = (r * ro).max(0.5);
        let rm_phys = rm_true * self.xf.phys_per_brush;
        let (rm, subpixel_att) = if !aliased && !has_mips && rm_phys < 0.5 && self.xf.phys_per_brush > 0.0 {
            ((0.5 / self.xf.phys_per_brush).max(rm_true), (rm_phys / 0.5).clamp(0.0, 1.0))
        } else {
            (rm_true, 1.0)
        };
        let mips_ref = if dual { self.assets.dual_tip.as_deref() } else { self.assets.tip.as_deref() };
        let padded_ref = if dual { self.assets.dual_tip_padded.as_deref() } else { self.assets.tip_padded.as_deref() };
        let (level, inv_scale, tw, th) = match mips_ref {
            Some(m) => {
                let (w0, h0, _) = m.levels.first().map_or((1, 1, &[][..]), |(w, h, data)| (*w, *h, data.as_slice()));
                let big = w0.max(h0) as f32;
                let phys_diam = (2.0 * r * ro.max(0.25) * self.xf.phys_per_brush).max(1.0);
                (m.level_for(phys_diam), big / (2.0 * r), w0 as f32, h0 as f32)
            }
            None => (0, 1.0, 1.0, 1.0),
        };

        let r_phys = r * self.xf.phys_per_brush;
        let use_sampled_affine = has_mips && !aliased && proj.is_none() && padded_ref.is_some();
        let use_slice_cache = use_sampled_affine && (r_phys <= 8.0 || b.spacing < 0.15);

        let (sn, cs, x0, y0, x1, y1, sampled_affine) = if use_sampled_affine
            && let Some(pm_all) = padded_ref
            && let Some(pm) = pm_all.levels.get(level)
        {
            if pm.pfx_min >= pm.pfx_max || pm.pfy_min >= pm.pfy_max {
                return None;
            }
            let (exact_sn, exact_cs) = d.angle.sin_cos();
            let slice_params = if use_slice_cache {
                let (angle_bin, q_angle, r_bin, q_r, ro_bin, q_ro) = if r_phys <= 8.0 {
                    // Quantize angle finely enough that edge displacement is < 0.4/255 px (`r_phys * dtheta/2 <= 0.0016 px`).
                    let bins = if r_phys <= 2.0 {
                        4096.0
                    } else if r_phys <= 4.0 {
                        8192.0
                    } else {
                        16384.0
                    };
                    let angle_norm = d.angle.rem_euclid(std::f32::consts::TAU);
                    let angle_bin = ((angle_norm / std::f32::consts::TAU) * bins).round() as i32;
                    let q_angle = (angle_bin as f32 / bins) * std::f32::consts::TAU;
                    // Scale-invariant top-11-bit mantissa quantization (`< 2^-12` relative error at any zoom depth).
                    let r_bin_raw = r.to_bits().saturating_add(0x0800) & !0x0fff;
                    let q_r_raw = f32::from_bits(r_bin_raw);
                    let (r_bin, q_r) = if q_r_raw.is_finite() && q_r_raw > 0.0 { (r_bin_raw, q_r_raw) } else { (r.to_bits(), r) };
                    let ro_bin_raw = ro.to_bits().saturating_add(0x0800) & !0x0fff;
                    let q_ro_raw = f32::from_bits(ro_bin_raw);
                    let (ro_bin, q_ro) = if q_ro_raw.is_finite() && q_ro_raw > 0.0 { (ro_bin_raw, q_ro_raw.min(1.0)) } else { (ro.to_bits(), ro) };
                    (angle_bin, q_angle, r_bin, q_r, ro_bin, q_ro)
                } else {
                    (d.angle.to_bits() as i32, d.angle, r.to_bits(), r, ro.to_bits(), ro)
                };
                let flips = u8::from(d.flip_x) | (u8::from(d.flip_y) << 1);
                let key = SampledSliceKey { dual, level, angle_bin, r_bin, ro_bin, flips };
                let mut cache = self.sampled_slice_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some((lk, lp)) = cache.last
                    && lk == key
                {
                    lp
                } else if let Some(&cached) = cache.entries.get(&key) {
                    cache.last = Some((key, cached));
                    cached
                } else {
                    let q_inv_scale = tw.max(th) / (2.0 * q_r);
                    let (q_sn, q_cs) = q_angle.sin_cos();
                    let p = compute_sampled_slice_params(pm, tw, th, q_inv_scale, q_ro, q_cs, q_sn, fx, fy, self.xf.brush_per_phys_x, self.xf.brush_per_phys_y);
                    if cache.entries.len() < 256 {
                        cache.entries.insert(key, p);
                    }
                    cache.last = Some((key, p));
                    p
                }
            } else {
                compute_sampled_slice_params(pm, tw, th, inv_scale, ro, exact_cs, exact_sn, fx, fy, self.xf.brush_per_phys_x, self.xf.brush_per_phys_y)
            };
            let (x0, y0, x1, y1) = self.xf.clip_dab_rect_xy(cx + slice_params.dx_c, cy + slice_params.dy_c, slice_params.half_bx, slice_params.half_by)?;
            (exact_sn, exact_cs, x0, y0, x1, y1, Some(slice_params))
        } else {
            let (sn, cs) = d.angle.sin_cos();
            let reach_b = self.dab_reach_brush(d, dual);
            let (x0, y0, x1, y1) = self.xf.clip_dab_rect(cx, cy, reach_b)?;
            (sn, cs, x0, y0, x1, y1, None)
        };

        let profile =
            if has_mips { ScaledTipProfile { core: 0.0, shoulder: 1.0, reach: rm } } else { ScaledTipProfile::new(rm, hardness, self.xf.phys_per_brush) };
        let slack_brush = (0.5 / self.xf.phys_per_brush.max(1e-6)).min(rm.max(0.5));
        let reach = if aliased || has_mips { rm } else { profile.reach.max(rm) };
        let reach2 = (reach + slack_brush) * (reach + slack_brush);
        let small = !has_mips && !aliased && rm_phys < SMALL_TIP_RADIUS && subpixel_att >= 1.0;
        let small_reach2 = (reach + 0.75 * self.xf.brush_per_phys_x.max(self.xf.brush_per_phys_y) as f32).powi(2);
        let aliased_supersample = aliased && self.xf.phys_per_brush < 0.75;

        let dab_off_x = self.xf.cam_bx.sub(Double::scalar(cx)).value();
        let dab_off_y = self.xf.cam_by.sub(Double::scalar(cy)).value();
        let (pfx_origin, pfy_origin, dfx_dx, dfy_dx, dfx_dy, dfy_dy) = if let Some(sp) = sampled_affine {
            let half_w = f64::from(self.xf.phys_w) * 0.5;
            let half_h = f64::from(self.xf.phys_h) * 0.5;
            let dx_x0 = dab_off_x + (f64::from(x0) + 0.5 - half_w) * self.xf.brush_per_phys_x;
            let dy_y0 = dab_off_y + (f64::from(y0) + 0.5 - half_h) * self.xf.brush_per_phys_y;
            let pfx0 = (dx_x0 * f64::from(sp.cs * fx) - dy_y0 * f64::from(sp.sn * fx)) * sp.sx + 0.5 * (sp.mw as f64 + 1.0);
            let pfy0 = (dx_x0 * f64::from(sp.sn * fy) + dy_y0 * f64::from(sp.cs * fy)) * sp.sy + 0.5 * (sp.mh as f64 + 1.0);
            (pfx0, pfy0, sp.dfx_dx, sp.dfy_dx, sp.dfx_dy, sp.dfy_dy)
        } else {
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
        };
        let fast_round = !dual && !has_mips && !aliased && !small && proj.is_none() && !noise && !tex_tip;
        let fast_sampled = use_sampled_affine && !dual && !wet && !self.per_dab_color && !noise && !tex_tip;
        let a_ux = cs * fx * ro;
        let a_uy = -sn * fx * ro;
        let a_vx = -sn * fy;
        let a_vy = -cs * fy;
        // Conservative squared core radius so float rounding never misclassifies an edge pixel.
        let safe_core = (profile.core - 1e-4 * rm.max(1.0)).max(0.0);
        let core2 = safe_core * safe_core;
        Some(PreparedDab {
            x0,
            y0,
            x1,
            y1,
            dual,
            cx,
            cy,
            dab_off_x,
            dab_off_y,
            alpha: d.alpha,
            opacity: d.opacity,
            color: d.color,
            depth: d.depth,
            wet,
            noise,
            tex_tip,
            tex_scale,
            tex_mode,
            aliased,
            square: b.square,
            aliased_supersample,
            small,
            r,
            ro,
            rm,
            subpixel_att,
            slack_brush,
            reach2,
            small_reach2,
            profile,
            sn,
            cs,
            fx,
            fy,
            proj,
            level,
            inv_scale,
            tw,
            th,
            fast_round,
            use_sampled_affine,
            fast_sampled,
            pfx_origin,
            pfy_origin,
            dfx_dx,
            dfy_dx,
            dfx_dy,
            dfy_dy,
            a_ux,
            a_uy,
            a_vx,
            a_vy,
            core2,
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compute_sampled_slice_params(
    pm: &PaddedMipLevel,
    tw: f32,
    th: f32,
    inv_scale: f32,
    ro: f32,
    cs: f32,
    sn: f32,
    fx: f32,
    fy: f32,
    dbx: f64,
    dby: f64,
) -> SampledSliceParams {
    let mw_f = pm.w as f32;
    let mh_f = pm.h as f32;
    let u_min_raw = (((pm.pfx_min - 0.5) / mw_f) * tw - tw * 0.5) / inv_scale - 1e-3;
    let u_max_raw = (((pm.pfx_max - 0.5) / mw_f) * tw - tw * 0.5) / inv_scale + 1e-3;
    let typ_min = ((pm.pfy_min - 0.5) / mh_f) * th;
    let typ_max = ((pm.pfy_max - 0.5) / mh_f) * th;
    let v_min_raw = -ro * (typ_max - th * 0.5) / inv_scale - 1e-3;
    let v_max_raw = -ro * (typ_min - th * 0.5) / inv_scale + 1e-3;
    let u_c = 0.5 * (u_min_raw + u_max_raw);
    let u_h = 0.5 * (u_max_raw - u_min_raw);
    let v_c = 0.5 * (v_min_raw + v_max_raw);
    let v_h = 0.5 * (v_max_raw - v_min_raw);
    let dx_c = f64::from(u_c * fx * cs - v_c * fy * sn);
    let dy_c = f64::from(-(u_c * fx * sn + v_c * fy * cs));
    let half_bx = f64::from(cs.abs() * u_h + sn.abs() * v_h) + dbx.max(dby) * 0.5;
    let half_by = f64::from(sn.abs() * u_h + cs.abs() * v_h) + dbx.max(dby) * 0.5;
    let sx = (f64::from(inv_scale) / f64::from(tw)) * f64::from(mw_f);
    let sy = (f64::from(inv_scale) / (f64::from(ro) * f64::from(th))) * f64::from(mh_f);
    let dfx_dx = dbx * f64::from(cs * fx) * sx;
    let dfy_dx = dbx * f64::from(sn * fy) * sy;
    let dfx_dy = dby * f64::from(-sn * fx) * sx;
    let dfy_dy = dby * f64::from(cs * fy) * sy;
    SampledSliceParams { cs, sn, dx_c, dy_c, half_bx, half_by, sx, sy, dfx_dx, dfy_dx, dfx_dy, dfy_dy, mw: pm.w, mh: pm.h }
}

pub(super) struct PreparedDab {
    pub(super) x0: u32,
    pub(super) y0: u32,
    pub(super) x1: u32,
    pub(super) y1: u32,
    pub(super) dual: bool,
    cx: f64,
    cy: f64,
    pub(super) dab_off_x: f64,
    pub(super) dab_off_y: f64,
    pub(super) alpha: f32,
    pub(super) opacity: f32,
    color: [f32; 4],
    pub(super) depth: f32,
    pub(super) wet: bool,
    pub(super) noise: bool,
    pub(super) tex_tip: bool,
    pub(super) tex_scale: f32,
    pub(super) tex_mode: MaskMode,
    aliased: bool,
    square: bool,
    aliased_supersample: bool,
    small: bool,
    r: f32,
    ro: f32,
    rm: f32,
    subpixel_att: f32,
    slack_brush: f32,
    reach2: f32,
    small_reach2: f32,
    profile: ScaledTipProfile,
    sn: f32,
    cs: f32,
    fx: f32,
    fy: f32,
    proj: Option<(f32, f32, f32)>,
    level: usize,
    inv_scale: f32,
    tw: f32,
    th: f32,
    pub(super) fast_round: bool,
    pub(super) use_sampled_affine: bool,
    pub(super) fast_sampled: bool,
    pfx_origin: f64,
    pfy_origin: f64,
    dfx_dx: f64,
    dfy_dx: f64,
    dfx_dy: f64,
    dfy_dy: f64,
    a_ux: f32,
    a_uy: f32,
    a_vx: f32,
    a_vy: f32,
    pub(super) core2: f32,
}

impl PreparedDab {
    pub(super) fn samples(&self) -> u64 {
        u64::from(self.x1 - self.x0).saturating_mul(u64::from(self.y1 - self.y0))
    }
}

pub(super) struct DabSampler<'a> {
    pub(super) pd: &'a PreparedDab,
    pub(super) dbx: f64,
    pub(super) dby: f64,
    pub(super) mips: Option<&'a Mips>,
}

impl DabSampler<'_> {
    #[inline]
    fn to_tip(&self, dx: f32, dy: f32) -> (f32, f32) {
        let (mut ux, mut uy) = (dx, -dy);
        if let Some((ax, ay, k)) = self.pd.proj {
            let t = (ux * ax + uy * ay) * k;
            ux += t * ax;
            uy += t * ay;
        }
        ((ux * self.pd.cs + uy * self.pd.sn) * self.pd.fx, (-ux * self.pd.sn + uy * self.pd.cs) * self.pd.fy)
    }

    fn sample_square(&self, dx_base: f64, dy_base: f64) -> Option<(f32, f32)> {
        if self.pd.aliased_supersample {
            let mut hits = 0u32;
            for sy in SUBPIXEL {
                for sx in SUBPIXEL {
                    let bx = (self.pd.cx + dx_base + sx * self.dbx).floor() + 0.5;
                    let by = (self.pd.cy + dy_base + sy * self.dby).floor() + 0.5;
                    if ((bx - self.pd.cx).abs() as f32) < self.pd.r && ((by - self.pd.cy).abs() as f32) < self.pd.r {
                        hits += 1;
                    }
                }
            }
            Some((hits as f32 / 16.0, 0.0))
        } else {
            let bx = (self.pd.cx + dx_base).floor() + 0.5;
            let by = (self.pd.cy + dy_base).floor() + 0.5;
            (((bx - self.pd.cx).abs() as f32) < self.pd.r && ((by - self.pd.cy).abs() as f32) < self.pd.r).then_some((1.0, 0.0))
        }
    }

    fn sample_aliased_round(&self, dx_base: f64, dy_base: f64) -> Option<(f32, f32)> {
        if self.pd.aliased_supersample {
            let mut hits = 0u32;
            for sy in SUBPIXEL {
                for sx in SUBPIXEL {
                    let bx = (self.pd.cx + dx_base + sx * self.dbx).floor() + 0.5;
                    let by = (self.pd.cy + dy_base + sy * self.dby).floor() + 0.5;
                    let (u, v) = self.to_tip((bx - self.pd.cx) as f32, (by - self.pd.cy) as f32);
                    if ((u * self.pd.ro).powi(2) + v * v).sqrt() <= self.pd.rm {
                        hits += 1;
                    }
                }
            }
            Some((hits as f32 / 16.0, 0.0))
        } else {
            let bx = (self.pd.cx + dx_base).floor() + 0.5;
            let by = (self.pd.cy + dy_base).floor() + 0.5;
            let (u, v) = self.to_tip((bx - self.pd.cx) as f32, (by - self.pd.cy) as f32);
            let d2 = (u * self.pd.ro).powi(2) + v * v;
            if d2 >= self.pd.reach2 {
                return None;
            }
            let dd = d2.sqrt();
            Some((if dd <= self.pd.rm { 1.0 } else { 0.0 }, dd / self.pd.rm))
        }
    }

    pub(super) fn sample(&self, dx_base: f64, dy_base: f64) -> Option<(f32, f32)> {
        if self.pd.aliased && self.pd.square {
            return self.sample_square(dx_base, dy_base);
        }
        match self.mips {
            None if self.pd.small => {
                let (u0, v0) = self.to_tip(dx_base as f32, dy_base as f32);
                let d2 = (u0 * self.pd.ro).powi(2) + v0 * v0;
                if d2 >= self.pd.small_reach2 {
                    return None;
                }
                let mut sum = 0.0f32;
                for sy in SUBPIXEL {
                    for sx in SUBPIXEL {
                        let (su, sv) = self.to_tip((dx_base + sx * self.dbx) as f32, (dy_base + sy * self.dby) as f32);
                        let sd = ((su * self.pd.ro).powi(2) + sv * sv).sqrt();
                        sum += self.pd.profile.falloff(sd);
                    }
                }
                Some((sum / 16.0, d2.sqrt() / self.pd.rm))
            }
            None if self.pd.aliased => self.sample_aliased_round(dx_base, dy_base),
            None => {
                let (u, v) = self.to_tip(dx_base as f32, dy_base as f32);
                let d2 = (u * self.pd.ro).powi(2) + v * v;
                if d2 >= self.pd.reach2 {
                    return None;
                }
                let dd = d2.sqrt();
                Some((self.pd.profile.coverage(dd, self.pd.slack_brush) * self.pd.subpixel_att, dd / self.pd.rm))
            }
            Some(m) => {
                let (dx_s, dy_s) = if self.pd.aliased {
                    let bx = (self.pd.cx + dx_base).floor() + 0.5;
                    let by = (self.pd.cy + dy_base).floor() + 0.5;
                    ((bx - self.pd.cx) as f32, (by - self.pd.cy) as f32)
                } else {
                    (dx_base as f32, dy_base as f32)
                };
                let (u, v) = self.to_tip(dx_s, dy_s);
                let (txp, typ) = (u * self.pd.inv_scale + self.pd.tw * 0.5, -(v / self.pd.ro) * self.pd.inv_scale + self.pd.th * 0.5);
                if txp < -1.0 || typ < -1.0 || txp > self.pd.tw + 1.0 || typ > self.pd.th + 1.0 {
                    return None;
                }
                let s = m.sample_clamped(self.pd.level, txp / self.pd.tw, typ / self.pd.th);
                let val = if self.pd.aliased { if s >= 0.5 { 1.0 } else { 0.0 } } else { s };
                Some((val, 1.0 - s))
            }
        }
    }
}

#[inline]
pub(super) fn deposit_dab_pixel(tile: &mut AccumTile, ti: usize, pd: &PreparedDab, per_dab_color: bool, v: f32, rn: f32) {
    if pd.dual {
        if let Some(slot) = tile.dual.get_mut(ti) {
            let c = *slot;
            if 1.0 > c {
                *slot = c + v * (1.0 - c);
                tile.touched = true;
            }
        }
        return;
    }
    if pd.wet
        && let Some(slot) = tile.depth.get_mut(ti)
    {
        *slot = slot.max((1.0 - rn).clamp(0.0, 1.0));
    }
    if let Some(cov_slot) = tile.cov.get_mut(ti) {
        let c = *cov_slot;
        let nv = if pd.opacity > c { c + v * (pd.opacity - c) } else { c };
        if nv > c {
            if per_dab_color {
                let k = if c < 1.0 { (nv - c) / (1.0 - c) } else { 0.0 };
                if let Some(col_slot) = tile.col.get_mut(ti) {
                    for (dst, &dc) in col_slot.iter_mut().zip(&pd.color) {
                        *dst = dc * k + *dst * (1.0 - k);
                    }
                }
            }
            *cov_slot = nv;
            tile.touched = true;
        }
    }
}

fn tile_active_min_cov(tile: &AccumTile, tile_w: usize, tile_h: usize) -> f32 {
    let stride = WORLD_BRUSH_TILE as usize;
    let mut m = f32::INFINITY;
    for row in tile.cov.chunks_exact(stride).take(tile_h) {
        for &c in row.get(..tile_w).unwrap_or_default() {
            if c < m {
                m = c;
            }
        }
    }
    if m.is_finite() { m } else { 0.0 }
}

struct TileSpan {
    tile_y0: u32,
    lx0: usize,
    lx1: usize,
    ly0: usize,
    ly1: usize,
    dx0: f64,
    full_tile: bool,
}

fn fill_core_tile(tile: &mut AccumTile, span: &TileSpan, opacity: f32, alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let stride = WORLD_BRUSH_TILE as usize;
    let mut wrote = false;
    if alpha >= 1.0 {
        for ly in span.ly0..span.ly1 {
            let row = tile.cov.get_mut(ly * stride + span.lx0..ly * stride + span.lx1).unwrap_or_default();
            for c in row {
                if opacity > *c {
                    *c = opacity;
                    wrote = true;
                }
            }
        }
        if wrote {
            tile.touched = true;
        }
        if span.full_tile && opacity > tile.min_cov {
            tile.min_cov = opacity;
        }
        return;
    }
    let mut local_min = f32::INFINITY;
    for ly in span.ly0..span.ly1 {
        let row = tile.cov.get_mut(ly * stride + span.lx0..ly * stride + span.lx1).unwrap_or_default();
        for c in row {
            if opacity > *c {
                *c += alpha * (opacity - *c);
                wrote = true;
            }
            if *c < local_min {
                local_min = *c;
            }
        }
    }
    if wrote {
        tile.touched = true;
    }
    if span.full_tile && local_min.is_finite() && local_min > tile.min_cov {
        tile.min_cov = local_min;
    }
}

fn accum_round_early_out(tile: &mut AccumTile, ctx: &StrokeRenderCtx, span: &TileSpan, pd: &PreparedDab) {
    let half_h = f64::from(ctx.xf.phys_h) * 0.5;
    let dby = ctx.xf.brush_per_phys_y;
    let du_dx = ctx.xf.brush_per_phys_x as f32 * pd.a_ux;
    let dv_dx = ctx.xf.brush_per_phys_x as f32 * pd.a_vx;
    let stride = WORLD_BRUSH_TILE as usize;
    let dx0_f = span.dx0 as f32;

    // Pure soft-round (`core == 0.0`, e.g. Airbrush Soft / Soft Round):
    // process 4-wide chunks with ZERO inner-loop branches and ZERO float reductions
    // so LLVM emits packed SSE2/AVX2 (`sqrtps`/`divps`/`mulps`) while preserving
    // exact IEEE-754 operation order identical to `ScaledTipProfile::coverage`.
    if pd.profile.core == 0.0 {
        if pd.alpha <= 0.0 || pd.subpixel_att <= 0.0 || pd.opacity <= 0.0 {
            return;
        }
        let shoulder = pd.profile.shoulder;
        let reach_limit = pd.profile.reach + pd.slack_brush;
        let sub_att = pd.subpixel_att;
        let alpha = pd.alpha;
        let opacity = pd.opacity;
        let mut min_lanes = [f32::INFINITY; 4];
        let mut rem_min = f32::INFINITY;
        for ly in span.ly0..span.ly1 {
            let py = span.tile_y0 + ly as u32;
            let dy_f = (pd.dab_off_y + (f64::from(py) + 0.5 - half_h) * dby) as f32;
            let u_row = dx0_f * pd.a_ux + dy_f * pd.a_uy;
            let v_row = dx0_f * pd.a_vx + dy_f * pd.a_vy;
            let row = tile.cov.get_mut(ly * stride + span.lx0..ly * stride + span.lx1).unwrap_or_default();
            let (chunks, rem) = row.as_chunks_mut::<4>();
            let mut base_i = 0_u32;
            for chunk in chunks {
                let mut us = [0.0_f32; 4];
                let mut vs = [0.0_f32; 4];
                for lane in 0..4 {
                    let lf = (base_i + lane as u32) as f32;
                    us[lane] = u_row + lf * du_dx;
                    vs[lane] = v_row + lf * dv_dx;
                }
                for lane in 0..4 {
                    let dd = (us[lane] * us[lane] + vs[lane] * vs[lane]).sqrt();
                    let mask = if dd < reach_limit { 1.0_f32 } else { 0.0_f32 };
                    let x = dd / shoulder;
                    let vv = ((soft_exp(x * x) * sub_att) * alpha) * mask;
                    let c = chunk[lane];
                    let gap = (opacity - c).max(0.0);
                    let next_c = c + vv * gap;
                    chunk[lane] = next_c;
                    min_lanes[lane] = min_lanes[lane].min(next_c);
                }
                base_i += 4;
            }
            for (k, cov_slot) in rem.iter_mut().enumerate() {
                let lf = (base_i + k as u32) as f32;
                let u = u_row + lf * du_dx;
                let v = v_row + lf * dv_dx;
                let dd = (u * u + v * v).sqrt();
                let mask = if dd < reach_limit { 1.0_f32 } else { 0.0_f32 };
                let x = dd / shoulder;
                let vv = ((soft_exp(x * x) * sub_att) * alpha) * mask;
                let c = *cov_slot;
                let gap = (opacity - c).max(0.0);
                let next_c = c + vv * gap;
                *cov_slot = next_c;
                rem_min = rem_min.min(next_c);
            }
        }
        tile.touched = true;
        if span.full_tile {
            let local_min = min_lanes[0].min(min_lanes[1]).min(min_lanes[2]).min(min_lanes[3]).min(rem_min);
            if local_min.is_finite() && local_min > tile.min_cov {
                tile.min_cov = local_min;
            }
        }
        return;
    }

    let mut wrote = false;
    let mut local_min = f32::INFINITY;
    for ly in span.ly0..span.ly1 {
        let py = span.tile_y0 + ly as u32;
        let dy_f = (pd.dab_off_y + (f64::from(py) + 0.5 - half_h) * dby) as f32;
        let u_row = dx0_f * pd.a_ux + dy_f * pd.a_uy;
        let v_row = dx0_f * pd.a_vx + dy_f * pd.a_vy;
        let row = tile.cov.get_mut(ly * stride + span.lx0..ly * stride + span.lx1).unwrap_or_default();
        for (i, cov_slot) in row.iter_mut().enumerate() {
            let c = *cov_slot;
            if c >= pd.opacity {
                if span.full_tile && c < local_min {
                    local_min = c;
                }
                continue;
            }
            let lf = i as f32;
            let u = u_row + lf * du_dx;
            let v = v_row + lf * dv_dx;
            let d2 = u * u + v * v;
            if d2 < pd.reach2 {
                let vv = pd.profile.coverage(d2.sqrt(), pd.slack_brush) * pd.subpixel_att * pd.alpha;
                if vv > 0.0 {
                    let nv = c + vv * (pd.opacity - c);
                    *cov_slot = nv;
                    wrote = true;
                    if span.full_tile && nv < local_min {
                        local_min = nv;
                    }
                    continue;
                }
            }
            if span.full_tile && c < local_min {
                local_min = c;
            }
        }
    }
    if wrote {
        tile.touched = true;
    }
    if span.full_tile && local_min.is_finite() && local_min > tile.min_cov {
        tile.min_cov = local_min;
    }
}

fn accum_round_wet_or_color(tile: &mut AccumTile, ctx: &StrokeRenderCtx, span: &TileSpan, pd: &PreparedDab) {
    let half_h = f64::from(ctx.xf.phys_h) * 0.5;
    let dby = ctx.xf.brush_per_phys_y;
    let du_dx = ctx.xf.brush_per_phys_x as f32 * pd.a_ux;
    let dv_dx = ctx.xf.brush_per_phys_x as f32 * pd.a_vx;
    let stride = WORLD_BRUSH_TILE as usize;
    let inv_rm = 1.0 / pd.rm;
    let dx0_f = span.dx0 as f32;
    if pd.wet && !ctx.per_dab_color {
        let mut wrote = false;
        for ly in span.ly0..span.ly1 {
            let py = span.tile_y0 + ly as u32;
            let dy_f = (pd.dab_off_y + (f64::from(py) + 0.5 - half_h) * dby) as f32;
            let u_row = dx0_f * pd.a_ux + dy_f * pd.a_uy;
            let v_row = dx0_f * pd.a_vx + dy_f * pd.a_vy;
            let cov_row = tile.cov.get_mut(ly * stride + span.lx0..ly * stride + span.lx1).unwrap_or_default();
            let depth_row = tile.depth.get_mut(ly * stride + span.lx0..ly * stride + span.lx1).unwrap_or_default();
            for (i, (cov_slot, depth_slot)) in cov_row.iter_mut().zip(depth_row.iter_mut()).enumerate() {
                let lf = i as f32;
                let u = u_row + lf * du_dx;
                let v = v_row + lf * dv_dx;
                let d2 = u * u + v * v;
                if d2 >= pd.reach2 {
                    continue;
                }
                let dd = d2.sqrt();
                let vv = pd.profile.coverage(dd, pd.slack_brush) * pd.subpixel_att * pd.alpha;
                if vv <= 0.0 {
                    continue;
                }
                *depth_slot = depth_slot.max((1.0 - dd * inv_rm).clamp(0.0, 1.0));
                let c = *cov_slot;
                if pd.opacity > c {
                    *cov_slot = c + vv * (pd.opacity - c);
                    wrote = true;
                }
            }
        }
        if wrote {
            tile.touched = true;
        }
        return;
    }
    for ly in span.ly0..span.ly1 {
        let py = span.tile_y0 + ly as u32;
        let dy_f = (pd.dab_off_y + (f64::from(py) + 0.5 - half_h) * dby) as f32;
        let u_row = dx0_f * pd.a_ux + dy_f * pd.a_uy;
        let v_row = dx0_f * pd.a_vx + dy_f * pd.a_vy;
        let row_base = ly * stride + span.lx0;
        for i in 0..(span.lx1 - span.lx0) {
            let lf = i as f32;
            let u = u_row + lf * du_dx;
            let v = v_row + lf * dv_dx;
            let d2 = u * u + v * v;
            if d2 >= pd.reach2 {
                continue;
            }
            let dd = d2.sqrt();
            let vv = pd.profile.coverage(dd, pd.slack_brush) * pd.subpixel_att * pd.alpha;
            if vv <= 0.0 {
                continue;
            }
            deposit_dab_pixel(tile, row_base + i, pd, ctx.per_dab_color, vv, dd * inv_rm);
        }
    }
}

/// Equivalence-preserving fast Round accumulation on a single 64×64 tile:
/// uses isotropic circle-AABB cull, exact 4-corner convex interior `core` fill,
/// and strict `0/255`-equivalent saturation early-out (`!wet && !per_dab_color`).
fn accumulate_fast_round_tile(tile: &mut AccumTile, ctx: &StrokeRenderCtx, tx: u32, ty: u32, pd: &PreparedDab) -> u64 {
    let tile_x0 = tx * WORLD_BRUSH_TILE;
    let tile_y0 = ty * WORLD_BRUSH_TILE;
    let tile_w = ctx.xf.phys_w.saturating_sub(tile_x0).min(WORLD_BRUSH_TILE);
    let tile_h = ctx.xf.phys_h.saturating_sub(tile_y0).min(WORLD_BRUSH_TILE);
    let px0 = tile_x0.max(pd.x0);
    let px1 = (tile_x0 + tile_w).min(pd.x1);
    let py0 = tile_y0.max(pd.y0);
    let py1 = (tile_y0 + tile_h).min(pd.y1);
    if px0 >= px1 || py0 >= py1 {
        return 0;
    }
    let can_early_out = !pd.wet && !ctx.per_dab_color;
    if can_early_out && tile.min_cov >= pd.opacity {
        return 1;
    }

    let half_w = f64::from(ctx.xf.phys_w) * 0.5;
    let half_h = f64::from(ctx.xf.phys_h) * 0.5;
    let dx0 = pd.dab_off_x + (f64::from(px0) + 0.5 - half_w) * ctx.xf.brush_per_phys_x;
    let dx1 = pd.dab_off_x + (f64::from(px1 - 1) + 0.5 - half_w) * ctx.xf.brush_per_phys_x;
    let dy0 = pd.dab_off_y + (f64::from(py0) + 0.5 - half_h) * ctx.xf.brush_per_phys_y;
    let dy1 = pd.dab_off_y + (f64::from(py1 - 1) + 0.5 - half_h) * ctx.xf.brush_per_phys_y;

    if pd.ro >= 1.0 - 1e-6 {
        let near_x = if dx0 > 0.0 {
            dx0
        } else if dx1 < 0.0 {
            dx1
        } else {
            0.0
        };
        let near_y = if dy0 > 0.0 {
            dy0
        } else if dy1 < 0.0 {
            dy1
        } else {
            0.0
        };
        if (near_x * near_x + near_y * near_y) as f32 >= pd.reach2 + 1e-3 * pd.reach2.max(1.0) {
            return 1;
        }
    }

    let samples = u64::from(px1 - px0).saturating_mul(u64::from(py1 - py0));
    let span = TileSpan {
        tile_y0,
        lx0: (px0 - tile_x0) as usize,
        lx1: (px1 - tile_x0) as usize,
        ly0: (py0 - tile_y0) as usize,
        ly1: (py1 - tile_y0) as usize,
        dx0,
        full_tile: px0 == tile_x0 && px1 == tile_x0 + tile_w && py0 == tile_y0 && py1 == tile_y0 + tile_h,
    };

    if can_early_out && pd.subpixel_att >= 1.0 && pd.core2 > 0.0 {
        let corner_d2 = |dx: f64, dy: f64| -> f32 {
            let u = dx as f32 * pd.a_ux + dy as f32 * pd.a_uy;
            let v = dx as f32 * pd.a_vx + dy as f32 * pd.a_vy;
            u * u + v * v
        };
        let max_d2 = corner_d2(dx0, dy0).max(corner_d2(dx1, dy0)).max(corner_d2(dx0, dy1)).max(corner_d2(dx1, dy1));
        if max_d2 <= pd.core2 {
            fill_core_tile(tile, &span, pd.opacity, pd.alpha);
            return samples;
        }
    }

    if can_early_out {
        accum_round_early_out(tile, ctx, &span, pd);
    } else {
        accum_round_wet_or_color(tile, ctx, &span, pd);
    }
    samples
}

/// Evaluate whether `pd` is mathematically constant across the entire `tile_w × tile_h` sub-tile
/// and, if so, apply it directly to `tile`'s scalar uniform state in O(1) (eliminating 4,096×
/// per-pixel work for giant deep-zoom ancestor strokes while keeping hard AA rims bit-exact).
fn try_accumulate_uniform_dab(tile: &mut AccumTile, ctx: &StrokeRenderCtx, tx: u32, ty: u32, pd: &PreparedDab) -> bool {
    if !tile.uniform || pd.small || pd.aliased_supersample {
        return false;
    }
    let tile_x0 = tx * WORLD_BRUSH_TILE;
    let tile_y0 = ty * WORLD_BRUSH_TILE;
    let tile_w = ctx.xf.phys_w.saturating_sub(tile_x0).min(WORLD_BRUSH_TILE);
    let tile_h = ctx.xf.phys_h.saturating_sub(tile_y0).min(WORLD_BRUSH_TILE);
    if tile_w == 0 || tile_h == 0 {
        return true;
    }
    // Must cover the entire active sub-tile (or miss it completely).
    let px0 = tile_x0.max(pd.x0);
    let px1 = (tile_x0 + tile_w).min(pd.x1);
    let py0 = tile_y0.max(pd.y0);
    let py1 = (tile_y0 + tile_h).min(pd.y1);
    if px0 >= px1 || py0 >= py1 {
        return true;
    }
    if px0 != tile_x0 || px1 != tile_x0 + tile_w || py0 != tile_y0 || py1 != tile_y0 + tile_h {
        return false;
    }
    let can_early_out = !pd.dual && !pd.wet && !ctx.per_dab_color;
    if can_early_out && tile.min_cov >= pd.opacity {
        return true;
    }

    let dbx = ctx.xf.brush_per_phys_x;
    let dby = ctx.xf.brush_per_phys_y;
    let span_b = (f64::from(tile_w) * dbx).max(f64::from(tile_h) * dby);
    let half_w = f64::from(ctx.xf.phys_w) * 0.5;
    let half_h = f64::from(ctx.xf.phys_h) * 0.5;
    let dx0 = pd.dab_off_x + (f64::from(tile_x0) + 0.5 - half_w) * dbx;
    let dx1 = pd.dab_off_x + (f64::from(tile_x0 + tile_w - 1) + 0.5 - half_w) * dbx;
    let dy0 = pd.dab_off_y + (f64::from(tile_y0) + 0.5 - half_h) * dby;
    let dy1 = pd.dab_off_y + (f64::from(tile_y0 + tile_h - 1) + 0.5 - half_h) * dby;
    let mips = if pd.dual { ctx.assets.dual_tip.as_deref() } else { ctx.assets.tip.as_deref() };
    let sampler = DabSampler { pd, dbx, dby, mips };

    // Exact convex solid-core shortcut: for un-textured, non-wet, non-noise round tips,
    // any sub-tile whose 4 corners lie inside `profile.core` has mathematically uniform
    // coverage `1.0` across all 4,096 pixels at ANY zoom (including 81.45× captures).
    let round_solid_core = mips.is_none() && !pd.aliased && !pd.wet && !pd.tex_tip && !pd.noise && pd.subpixel_att >= 1.0 && pd.profile.core > 0.0 && {
        let corner_d2 = |dx: f64, dy: f64| -> f32 {
            let (u, v) = sampler.to_tip(dx as f32, dy as f32);
            (u * pd.ro).powi(2) + v * v
        };
        let max_d2 = corner_d2(dx0, dy0).max(corner_d2(dx1, dy0)).max(corner_d2(dx0, dy1)).max(corner_d2(dx1, dy1));
        max_d2 <= pd.profile.core * pd.profile.core
    };

    let hash_origin = (!round_solid_core && (pd.noise || pd.aliased)).then(|| ctx.xf.tile_hash_origin(tile_x0, tile_y0));
    if !round_solid_core {
        let rm = f64::from(pd.rm.max(0.5));
        if span_b > rm * 1e-5 {
            return false;
        }
        if pd.tex_tip && span_b > f64::from(pd.tex_scale.max(0.01)) * 1e-5 {
            return false;
        }
        if let Some((hx0, fx0, hy0, fy0)) = hash_origin {
            let hx1 = ctx.xf.hash_cell_x(hx0, fx0, tile_w - 1, tile_x0 + tile_w - 1);
            let hy1 = ctx.xf.hash_cell_y(hy0, fy0, tile_h - 1, tile_y0 + tile_h - 1);
            if hx0 != hx1 || hy0 != hy1 {
                return false;
            }
        }
        if mips.is_some() {
            // Sampled tip: ensure entire sub-tile spans < 1e-4 of a single tip texel.
            if span_b * f64::from(pd.inv_scale) > 1e-4 {
                return false;
            }
        } else if !pd.aliased {
            // Round tip: guarantee we are NOT straddling a razor-sharp hard AA rim (`shoulder` tiny).
            // Distance to origin in tip-ellipse space is convex, so max distance is at one of the 4 corners.
            let corner_d2 = |dx: f64, dy: f64| -> f32 {
                let (u, v) = sampler.to_tip(dx as f32, dy as f32);
                (u * pd.ro).powi(2) + v * v
            };
            let max_d2 = corner_d2(dx0, dy0).max(corner_d2(dx1, dy0)).max(corner_d2(dx0, dy1)).max(corner_d2(dx1, dy1));
            let in_solid_core = pd.profile.core > 0.0 && max_d2 <= pd.profile.core * pd.profile.core;
            let smooth_shoulder = pd.profile.shoulder > 0.0 && span_b <= f64::from(pd.profile.shoulder) * 1e-4;
            if !in_solid_core && !smooth_shoulder {
                return false;
            }
        }
    }

    // Evaluate once at sub-tile center and apply exact scalar deposit formula.
    let cx = tile_x0 + tile_w / 2;
    let cy = tile_y0 + tile_h / 2;
    let dx_mid = pd.dab_off_x + (f64::from(cx) + 0.5 - half_w) * dbx;
    let dy_mid = pd.dab_off_y + (f64::from(cy) + 0.5 - half_h) * dby;
    let Some((mut val, rn)) = sampler.sample(dx_mid, dy_mid) else {
        return true;
    };
    if val <= 0.0 {
        return true;
    }
    if pd.noise
        && val < 1.0
        && let Some((hx0, _, hy0, _)) = hash_origin
    {
        let n = hash2(hx0, hy0, NOISE_SALT);
        let hard = if n < val { 1.0 } else { 0.0 };
        val += (hard - val) * 0.7;
    }
    if pd.tex_tip
        && let Some(pat) = ctx.assets.texture.as_deref()
    {
        let (tx0, ty0) = ctx.xf.tile_tex_origin(cx, cy, pat, pd.tex_scale);
        val = texture_combine(pd.tex_mode, val, sample_texture(pat, pd.tex_scale, tx0, ty0), pd.depth);
    }
    let v = val * pd.alpha;
    if v <= 0.0 {
        return true;
    }
    if pd.dual {
        let c = tile.u_dual;
        if 1.0 > c {
            tile.u_dual = c + v * (1.0 - c);
            tile.touched = true;
        }
        return true;
    }
    if pd.wet {
        tile.u_depth = tile.u_depth.max((1.0 - rn).clamp(0.0, 1.0));
    }
    let c = tile.u_cov;
    let nv = if pd.opacity > c { c + v * (pd.opacity - c) } else { c };
    if nv > c {
        if ctx.per_dab_color {
            let k = if c < 1.0 { (nv - c) / (1.0 - c) } else { 0.0 };
            for (dst, &dc) in tile.u_col.iter_mut().zip(&pd.color) {
                *dst = dc * k + *dst * (1.0 - k);
            }
        }
        tile.u_cov = nv;
        if can_early_out {
            tile.min_cov = nv;
        }
        tile.touched = true;
    }
    true
}

#[inline]
fn clip_linear_span(start: f32, step: f32, lo: f32, hi: f32, i_min: &mut i32, i_max: &mut i32) {
    if step.abs() <= 1e-12 {
        if start < lo || start > hi {
            *i_min = 1;
            *i_max = 0;
        }
        return;
    }
    let (t0, t1) = if step > 0.0 { ((lo - start) / step, (hi - start) / step) } else { ((hi - start) / step, (lo - start) / step) };
    let a = (t0 - 1e-4).ceil() as i32;
    let b = (t1 + 1e-4).floor() as i32;
    *i_min = (*i_min).max(a);
    *i_max = (*i_max).min(b);
}

struct TileClipBounds {
    tile_x0: u32,
    tile_y0: u32,
    tile_w: u32,
    tile_h: u32,
    px0: u32,
    py0: u32,
    px1: u32,
    py1: u32,
}

#[inline(always)]
fn sample_padded_exact(pm: &PaddedMipLevel, pd: &PreparedDab, dx_s: f32, dy_s: f32) -> Option<f32> {
    let u = pd.cs * pd.fx * dx_s - pd.sn * pd.fx * dy_s;
    let v = -pd.sn * pd.fy * dx_s - pd.cs * pd.fy * dy_s;
    let txp = u * pd.inv_scale + pd.tw * 0.5;
    let typ = -(v / pd.ro) * pd.inv_scale + pd.th * 0.5;
    if txp < -1.0 || typ < -1.0 || txp > pd.tw + 1.0 || typ > pd.th + 1.0 {
        return None;
    }
    let fx = (txp / pd.tw) * (pm.w as f32) - 0.5;
    let fy = (typ / pd.th) * (pm.h as f32) - 0.5;
    let (x0_f, y0_f) = (fx.floor(), fy.floor());
    let tx = fx - x0_f;
    let ty = fy - y0_f;
    let ix = x0_f as i64 + 1;
    let iy = y0_f as i64 + 1;
    if ix < 0 || iy < 0 || ix > pm.w as i64 || iy > pm.h as i64 {
        return Some(0.0);
    }
    let row_off = (iy as usize) * pm.pw + (ix as usize);
    let (Some(r0), Some(r1)) = (pm.data.get(row_off..row_off + 2), pm.data.get(row_off + pm.pw..row_off + pm.pw + 2)) else {
        return Some(0.0);
    };
    let a = r0[0] + (r0[1] - r0[0]) * tx;
    let b = r1[0] + (r1[1] - r1[0]) * tx;
    Some(a + (b - a) * ty)
}

fn accumulate_sampled_affine_tile(tile: &mut AccumTile, ctx: &StrokeRenderCtx, bounds: TileClipBounds, pd: &PreparedDab, pm: &PaddedMipLevel) -> u64 {
    let TileClipBounds { tile_x0, tile_y0, tile_w, tile_h, px0, py0, px1, py1 } = bounds;
    let can_early_out = !pd.dual && !pd.wet && !ctx.per_dab_color;
    let lx0 = (px0 - tile_x0) as usize;
    let lx1 = (px1 - tile_x0) as usize;
    let ly0 = (py0 - tile_y0) as usize;
    let ly1 = (py1 - tile_y0) as usize;
    let stride = WORLD_BRUSH_TILE as usize;

    // Early sub-box saturation cull before entering mip sampling loops.
    if can_early_out {
        let mut all_saturated = true;
        for ly in ly0..ly1 {
            let row = tile.cov.get(ly * stride + lx0..ly * stride + lx1).unwrap_or_default();
            if row.iter().any(|&c| c < pd.opacity) {
                all_saturated = false;
                break;
            }
        }
        if all_saturated {
            if px0 == tile_x0 && px1 == tile_x0 + tile_w && py0 == tile_y0 && py1 == tile_y0 + tile_h && pd.opacity > tile.min_cov {
                tile.min_cov = pd.opacity;
            }
            return 1;
        }
    }

    let n_cols = (px1 - px0) as i32;
    let dx_start = f64::from(px0 - pd.x0);
    let dy_start = f64::from(py0 - pd.y0);
    let fx_top = pd.pfx_origin + dx_start * pd.dfx_dx + dy_start * pd.dfx_dy;
    let fy_top = pd.pfy_origin + dx_start * pd.dfy_dx + dy_start * pd.dfy_dy;
    let dbx = ctx.xf.brush_per_phys_x;
    let dby = ctx.xf.brush_per_phys_y;
    let half_w = f64::from(ctx.xf.phys_w) * 0.5;
    let half_h = f64::from(ctx.xf.phys_h) * 0.5;
    let dx_base0 = pd.dab_off_x + (f64::from(px0) + 0.5 - half_w) * dbx;
    let dy_base0 = pd.dab_off_y + (f64::from(py0) + 0.5 - half_h) * dby;
    let mut charged = 0u64;

    if pd.fast_sampled {
        if pd.alpha <= 0.0 || pd.opacity <= 0.0 {
            return 1;
        }
        let mut wrote = false;
        for row_idx in 0..(py1 - py0) {
            let row_f = f64::from(row_idx);
            let fx_row = fx_top + row_f * pd.dfx_dy;
            let fy_row = fy_top + row_f * pd.dfy_dy;
            let mut i_min = 0i32;
            let mut i_max = n_cols - 1;
            clip_linear_span(fx_row as f32, pd.dfx_dx as f32, pm.pfx_min, pm.pfx_max, &mut i_min, &mut i_max);
            clip_linear_span(fy_row as f32, pd.dfy_dx as f32, pm.pfy_min, pm.pfy_max, &mut i_min, &mut i_max);
            if i_min > i_max {
                continue;
            }
            let ly = ly0 + row_idx as usize;
            let dy_s = (dy_base0 + row_f * dby) as f32;
            let row_slice = tile.cov.get_mut(ly * stride + lx0..ly * stride + lx1).unwrap_or_default();
            charged = charged.saturating_add((i_max - i_min + 1) as u64);
            for i in i_min..=i_max {
                let Some(cov_slot) = row_slice.get_mut(i as usize) else { continue };
                let c = *cov_slot;
                if c >= pd.opacity {
                    continue;
                }
                let dx_s = (dx_base0 + f64::from(i) * dbx) as f32;
                let Some(s) = sample_padded_exact(pm, pd, dx_s, dy_s) else {
                    continue;
                };
                if s <= 0.0 {
                    continue;
                }
                let v = s * pd.alpha;
                *cov_slot = c + v * (pd.opacity - c);
                wrote = true;
            }
        }
        if wrote {
            tile.touched = true;
        }
        if px0 == tile_x0 && px1 == tile_x0 + tile_w && py0 == tile_y0 && py1 == tile_y0 + tile_h && pd.opacity > tile.min_cov {
            tile.min_cov = tile.min_cov.max(tile_active_min_cov(tile, tile_w as usize, tile_h as usize));
        }
        return charged.max(1);
    }

    let tex_origin = pd.tex_tip.then(|| ctx.assets.texture.as_deref().map(|pat| (pat, ctx.xf.tile_tex_origin(px0, py0, pat, pd.tex_scale)))).flatten();
    let hash_origin = pd.noise.then(|| ctx.xf.tile_hash_origin(px0, py0));

    for row_idx in 0..(py1 - py0) {
        let row_f = f64::from(row_idx);
        let fx_row = fx_top + row_f * pd.dfx_dy;
        let fy_row = fy_top + row_f * pd.dfy_dy;
        let mut i_min = 0i32;
        let mut i_max = n_cols - 1;
        clip_linear_span(fx_row as f32, pd.dfx_dx as f32, pm.pfx_min, pm.pfx_max, &mut i_min, &mut i_max);
        clip_linear_span(fy_row as f32, pd.dfy_dx as f32, pm.pfy_min, pm.pfy_max, &mut i_min, &mut i_max);
        if i_min > i_max {
            continue;
        }
        let py = py0 + row_idx;
        let ly = (py - tile_y0) as usize;
        let dy_s = (dy_base0 + row_f * dby) as f32;
        let hy = hash_origin.map(|(_, _, hy0, fy0)| ctx.xf.hash_cell_y(hy0, fy0, row_idx, py));
        let row_tex_y = tex_origin.map(|(_, (_, ty0))| ty0 + f64::from(row_idx) * dby);
        charged = charged.saturating_add((i_max - i_min + 1) as u64);
        for i in i_min..=i_max {
            let sx_step = i as u32;
            let px = px0 + sx_step;
            let lx = (px - tile_x0) as usize;
            let ti = ly * stride + lx;
            if can_early_out && tile.cov.get(ti).copied().unwrap_or(0.0) >= pd.opacity {
                continue;
            }
            let dx_s = (dx_base0 + f64::from(i) * dbx) as f32;
            let Some(mut val) = sample_padded_exact(pm, pd, dx_s, dy_s) else {
                continue;
            };
            if val <= 0.0 {
                continue;
            }
            let rn = 1.0 - val;
            if let (Some((hx0, fx0, _, _)), Some(hy_val)) = (hash_origin, hy)
                && val < 1.0
            {
                let hx_val = ctx.xf.hash_cell_x(hx0, fx0, sx_step, px);
                let n = hash2(hx_val, hy_val, NOISE_SALT);
                let hard = if n < val { 1.0 } else { 0.0 };
                val += (hard - val) * 0.7;
            }
            if let (Some((pat, (tx0, _))), Some(wy)) = (tex_origin, row_tex_y) {
                let wx = tx0 + f64::from(sx_step) * dbx;
                val = texture_combine(pd.tex_mode, val, sample_texture(pat, pd.tex_scale, wx, wy), pd.depth);
            }
            let v = val * pd.alpha;
            if v <= 0.0 {
                continue;
            }
            deposit_dab_pixel(tile, ti, pd, ctx.per_dab_color, v, rn);
        }
    }
    if can_early_out && px0 == tile_x0 && px1 == tile_x0 + tile_w && py0 == tile_y0 && py1 == tile_y0 + tile_h && pd.opacity > tile.min_cov {
        tile.min_cov = tile.min_cov.max(tile_active_min_cov(tile, tile_w as usize, tile_h as usize));
    }
    charged.max(1)
}

pub(super) fn accumulate_dab_on_tile(tile: &mut AccumTile, ctx: &StrokeRenderCtx, tx: u32, ty: u32, pd: &PreparedDab) -> u64 {
    if tile.uniform && try_accumulate_uniform_dab(tile, ctx, tx, ty, pd) {
        return 1;
    }
    let tile_x0 = tx * WORLD_BRUSH_TILE;
    let tile_y0 = ty * WORLD_BRUSH_TILE;
    let tile_w = ctx.xf.phys_w.saturating_sub(tile_x0).min(WORLD_BRUSH_TILE);
    let tile_h = ctx.xf.phys_h.saturating_sub(tile_y0).min(WORLD_BRUSH_TILE);
    let px0 = tile_x0.max(pd.x0);
    let px1 = (tile_x0 + tile_w).min(pd.x1);
    let py0 = tile_y0.max(pd.y0);
    let py1 = (tile_y0 + tile_h).min(pd.y1);
    if px0 >= px1 || py0 >= py1 {
        return 0;
    }
    let can_early_out = !pd.dual && !pd.wet && !ctx.per_dab_color;
    if can_early_out && tile.min_cov >= pd.opacity {
        return 1;
    }
    if tile.uniform {
        tile.materialize_dense(ctx.wet, ctx.per_dab_color, ctx.has_dual);
    }
    if pd.fast_round {
        return accumulate_fast_round_tile(tile, ctx, tx, ty, pd);
    }
    if pd.use_sampled_affine
        && let Some(pm_all) = if pd.dual { ctx.assets.dual_tip_padded.as_deref() } else { ctx.assets.tip_padded.as_deref() }
        && let Some(pm) = pm_all.levels.get(pd.level)
    {
        return accumulate_sampled_affine_tile(tile, ctx, TileClipBounds { tile_x0, tile_y0, tile_w, tile_h, px0, py0, px1, py1 }, pd, pm);
    }

    let mips = if pd.dual { ctx.assets.dual_tip.as_deref() } else { ctx.assets.tip.as_deref() };
    let sampler = DabSampler { pd, dbx: ctx.xf.brush_per_phys_x, dby: ctx.xf.brush_per_phys_y, mips };
    let half_w = f64::from(ctx.xf.phys_w) * 0.5;
    let half_h = f64::from(ctx.xf.phys_h) * 0.5;
    let dbx = ctx.xf.brush_per_phys_x;
    let dby = ctx.xf.brush_per_phys_y;
    let stride = WORLD_BRUSH_TILE as usize;
    let tex_origin = pd.tex_tip.then(|| ctx.assets.texture.as_deref().map(|pat| (pat, ctx.xf.tile_tex_origin(px0, py0, pat, pd.tex_scale)))).flatten();
    let hash_origin = pd.noise.then(|| ctx.xf.tile_hash_origin(px0, py0));

    for py in py0..py1 {
        let dy_base = pd.dab_off_y + (f64::from(py) + 0.5 - half_h) * dby;
        let ly = (py - tile_y0) as usize;
        let sy_step = py - py0;
        let hy = hash_origin.map(|(_, _, hy0, fy0)| ctx.xf.hash_cell_y(hy0, fy0, sy_step, py));
        let row_tex_y = tex_origin.map(|(_, (_, ty0))| ty0 + f64::from(sy_step) * dby);
        for px in px0..px1 {
            let lx = (px - tile_x0) as usize;
            let ti = ly * stride + lx;
            if can_early_out && tile.cov.get(ti).copied().unwrap_or(0.0) >= pd.opacity {
                continue;
            }
            let dx_base = pd.dab_off_x + (f64::from(px) + 0.5 - half_w) * dbx;
            let Some((mut val, rn)) = sampler.sample(dx_base, dy_base) else {
                continue;
            };
            if val <= 0.0 {
                continue;
            }
            let sx_step = px - px0;
            if let (Some((hx0, fx0, _, _)), Some(hy_val)) = (hash_origin, hy)
                && val < 1.0
            {
                let hx_val = ctx.xf.hash_cell_x(hx0, fx0, sx_step, px);
                let n = hash2(hx_val, hy_val, NOISE_SALT);
                let hard = if n < val { 1.0 } else { 0.0 };
                val += (hard - val) * 0.7;
            }
            if let (Some((pat, (tx0, _))), Some(wy)) = (tex_origin, row_tex_y) {
                let wx = tx0 + f64::from(sx_step) * dbx;
                val = texture_combine(pd.tex_mode, val, sample_texture(pat, pd.tex_scale, wx, wy), pd.depth);
            }
            let v = val * pd.alpha;
            if v <= 0.0 {
                continue;
            }
            deposit_dab_pixel(tile, ti, pd, ctx.per_dab_color, v, rn);
        }
    }
    if can_early_out && px0 == tile_x0 && px1 == tile_x0 + tile_w && py0 == tile_y0 && py1 == tile_y0 + tile_h && pd.opacity > tile.min_cov {
        tile.min_cov = tile.min_cov.max(tile_active_min_cov(tile, tile_w as usize, tile_h as usize));
    }
    u64::from(px1 - px0).saturating_mul(u64::from(py1 - py0))
}

#[allow(clippy::too_many_arguments)]
fn try_finalize_uniform_tile(
    ctx: &StrokeRenderCtx,
    tile: &AccumTile,
    x0: u32,
    y0: u32,
    width: u32,
    height: u32,
    direct_premul: bool,
    opacity: f32,
    dual_mode: Option<MaskMode>,
    stroke_tex: Option<(&PatternImage, f32, MaskMode, f32)>,
    tex_origin: Option<(f64, f64)>,
    hash_origin: Option<(i32, f64, i32, f64)>,
) -> Option<Option<BrushTile>> {
    if !tile.uniform {
        return None;
    }
    let dbx = ctx.xf.brush_per_phys_x;
    let dby = ctx.xf.brush_per_phys_y;
    let span_b = (f64::from(width) * dbx).max(f64::from(height) * dby);
    let tex_const = stroke_tex.is_none_or(|(_, scale, _, _)| span_b <= f64::from(scale.max(0.01)) * 1e-5);
    let dissolve_const = hash_origin.is_none_or(|(hx0, fx0, hy0, fy0)| {
        ctx.xf.hash_cell_x(hx0, fx0, width - 1, x0 + width - 1) == hx0 && ctx.xf.hash_cell_y(hy0, fy0, height - 1, y0 + height - 1) == hy0
    });
    if !tex_const || !dissolve_const {
        return None;
    }
    let c = tile.u_cov;
    if c <= 0.0 {
        return Some(None);
    }
    let mut m = if ctx.brush.wet_edges { c * wet_factor(1.0 - tile.u_depth) } else { c };
    if let Some(dm) = dual_mode {
        m = mask_combine(dm, m, tile.u_dual, 1.0);
    }
    if let (Some((pat, scale, tmode, depth)), Some((tx0, ty0))) = (stroke_tex, tex_origin) {
        let wx = tx0 + f64::from(width / 2) * dbx;
        let wy = ty0 + f64::from(height / 2) * dby;
        m = texture_combine(tmode, m, sample_texture(pat, scale, wx, wy), depth);
    }
    let mut k = (m * opacity).clamp(0.0, 1.0);
    if k <= 0.0 {
        return Some(None);
    }
    if let Some((hx0, _, hy0, _)) = hash_origin {
        k = if hash2(hx0, hy0, ctx.brush.seed) < k { 1.0 } else { 0.0 };
        if k <= 0.0 {
            return Some(None);
        }
    }
    let (px, mask_val) = if ctx.erase {
        ([0.0, 0.0, 0.0, k], 0.0)
    } else {
        let src = if ctx.per_dab_color {
            let p = tile.u_col;
            [(p[0] / c).clamp(0.0, 1.0), (p[1] / c).clamp(0.0, 1.0), (p[2] / c).clamp(0.0, 1.0), (p[3] / c).clamp(0.0, 1.0)]
        } else {
            ctx.color
        };
        if direct_premul {
            let sa = (src[3] * k).clamp(0.0, 1.0);
            ([src[0] * sa, src[1] * sa, src[2] * sa, sa], 0.0)
        } else {
            (src, k)
        }
    };
    Some(Some(BrushTile { x0, y0, width, height, uniform_pixel: Some((px, mask_val)), pixels: Vec::new(), mask: Vec::new() }))
}

pub(super) fn finalize_single_tile(ctx: &StrokeRenderCtx, tx: u32, ty: u32, tile: &AccumTile) -> Option<BrushTile> {
    if !tile.touched {
        return None;
    }
    let x0 = tx * WORLD_BRUSH_TILE;
    let y0 = ty * WORLD_BRUSH_TILE;
    let width = ctx.xf.phys_w.saturating_sub(x0).min(WORLD_BRUSH_TILE);
    let height = ctx.xf.phys_h.saturating_sub(y0).min(WORLD_BRUSH_TILE);
    if width == 0 || height == 0 {
        return None;
    }
    let mode = blend_mode_to_paint(ctx.brush.mode);
    let behind = ctx.brush.behind && !ctx.erase;
    let direct_premul = ctx.erase || behind || matches!(mode, BlendMode::Normal | BlendMode::Dissolve);
    let opacity = ctx.brush.opacity.clamp(0.0, 1.0);
    let dual_mode = ctx.brush.dual_brush.as_deref().map(|d| mask_mode_to_paint(d.mode));
    let stroke_tex = ctx
        .brush
        .texture
        .as_ref()
        .filter(|tx_cfg| !tx_cfg.each_tip)
        .and_then(|tx_cfg| ctx.assets.texture.as_deref().map(|pat| (pat, tx_cfg.scale, mask_mode_to_paint(tx_cfg.mode), tx_cfg.depth.clamp(0.0, 1.0))));
    let tex_origin = stroke_tex.map(|(pat, scale, _, _)| ctx.xf.tile_tex_origin(x0, y0, pat, scale));
    let hash_origin = (mode == BlendMode::Dissolve).then(|| ctx.xf.tile_hash_origin(x0, y0));
    let dbx = ctx.xf.brush_per_phys_x;
    let dby = ctx.xf.brush_per_phys_y;
    let stride = WORLD_BRUSH_TILE as usize;

    // Fast O(1) uniform finalization when the accumulated sub-tile, stroke texture, and Dissolve
    // hash cell are all invariant across the sub-tile (zero 64 KiB heap allocation!).
    if let Some(res) = try_finalize_uniform_tile(ctx, tile, x0, y0, width, height, direct_premul, opacity, dual_mode, stroke_tex, tex_origin, hash_origin) {
        return res;
    }

    let mut pixels = vec![[0.0f32; 4]; TILE_PIXELS];
    let mut mask = if direct_premul { Vec::new() } else { vec![0.0f32; TILE_PIXELS] };
    let mut any_nonzero = false;

    for ly in 0..height as usize {
        let py = y0 + ly as u32;
        let row_tex_y = tex_origin.map(|(_, ty0)| ty0 + f64::from(ly as u32) * dby);
        let hy = hash_origin.map(|(_, _, hy0, fy0)| ctx.xf.hash_cell_y(hy0, fy0, ly as u32, py));
        let row_base = ly * stride;
        for lx in 0..width as usize {
            let i = row_base + lx;
            let c = if tile.uniform { tile.u_cov } else { tile.cov.get(i).copied().unwrap_or(0.0) };
            if c <= 0.0 {
                continue;
            }
            let mut m = if ctx.brush.wet_edges {
                let dp = if tile.uniform { tile.u_depth } else { tile.depth.get(i).copied().unwrap_or(0.0) };
                c * wet_factor(1.0 - dp)
            } else {
                c
            };
            if let Some(dm) = dual_mode {
                let dv = if tile.uniform { tile.u_dual } else { tile.dual.get(i).copied().unwrap_or(0.0) };
                m = mask_combine(dm, m, dv, 1.0);
            }
            if let (Some((pat, scale, tmode, depth)), Some((tx0, _)), Some(wy)) = (stroke_tex, tex_origin, row_tex_y) {
                let wx = tx0 + f64::from(lx as u32) * dbx;
                m = texture_combine(tmode, m, sample_texture(pat, scale, wx, wy), depth);
            }
            let mut k = (m * opacity).clamp(0.0, 1.0);
            if k <= 0.0 {
                continue;
            }
            if let (Some((hx0, fx0, _, _)), Some(hy_val)) = (hash_origin, hy) {
                let px = x0 + lx as u32;
                let hx_val = ctx.xf.hash_cell_x(hx0, fx0, lx as u32, px);
                k = if hash2(hx_val, hy_val, ctx.brush.seed) < k { 1.0 } else { 0.0 };
                if k <= 0.0 {
                    continue;
                }
            }
            any_nonzero = true;
            if ctx.erase {
                if let Some(slot) = pixels.get_mut(i) {
                    *slot = [0.0, 0.0, 0.0, k];
                }
            } else {
                let src = if ctx.per_dab_color && (tile.uniform || !tile.col.is_empty()) {
                    let p = if tile.uniform { tile.u_col } else { tile.col.get(i).copied().unwrap_or([0.0; 4]) };
                    [(p[0] / c).clamp(0.0, 1.0), (p[1] / c).clamp(0.0, 1.0), (p[2] / c).clamp(0.0, 1.0), (p[3] / c).clamp(0.0, 1.0)]
                } else {
                    ctx.color
                };
                if direct_premul {
                    let sa = (src[3] * k).clamp(0.0, 1.0);
                    if let Some(slot) = pixels.get_mut(i) {
                        *slot = [src[0] * sa, src[1] * sa, src[2] * sa, sa];
                    }
                } else {
                    if let Some(slot) = pixels.get_mut(i) {
                        *slot = src;
                    }
                    if let Some(mslot) = mask.get_mut(i) {
                        *mslot = k;
                    }
                }
            }
        }
    }
    any_nonzero.then_some(BrushTile { x0, y0, width, height, uniform_pixel: None, pixels, mask })
}

pub(super) struct Accumulator {
    pub(super) ctx: StrokeRenderCtx,
    pub(super) tiles: BTreeMap<(u32, u32), AccumTile>,
    pub(super) dabs_done: usize,
}

impl Accumulator {
    pub(super) fn new(stroke: &Stroke, brush: &StrokeBrush, assets: Arc<PreparedAssets>, xf: BrushTransform) -> Self {
        Self { ctx: StrokeRenderCtx::new(stroke, brush, assets, xf), tiles: BTreeMap::new(), dabs_done: 0 }
    }

    pub(super) fn accumulate_dab(&mut self, d: &Dab, dual: bool, work: &mut u64, max_work: u64, dirty: Option<&mut BTreeSet<(u32, u32)>>) -> Result<()> {
        if self.dabs_done >= MAX_STROKE_DABS {
            return Ok(());
        }
        self.dabs_done += 1;
        let Some(pd) = self.ctx.prepare_dab(d, dual) else {
            return Ok(());
        };
        let t0x = pd.x0 / WORLD_BRUSH_TILE;
        let t1x = (pd.x1 - 1) / WORLD_BRUSH_TILE;
        let t0y = pd.y0 / WORLD_BRUSH_TILE;
        let t1y = (pd.y1 - 1) / WORLD_BRUSH_TILE;
        let wet = self.ctx.wet;
        let per_dab_color = self.ctx.per_dab_color;
        let has_dual = self.ctx.has_dual;
        let mut dirty = dirty;
        for ty in t0y..=t1y {
            for tx in t0x..=t1x {
                let tile = self.tiles.entry((tx, ty)).or_insert_with(|| AccumTile::new(wet, per_dab_color, has_dual));
                let charged = accumulate_dab_on_tile(tile, &self.ctx, tx, ty, &pd);
                *work = work.saturating_add(charged);
                if *work > max_work {
                    return Err(err("World brush render budget reached; choose a closer view or smaller output"));
                }
                if let Some(set) = dirty.as_deref_mut() {
                    set.insert((tx, ty));
                }
            }
        }
        Ok(())
    }
}

/// Build canonical brush-space `StrokePoint`s from a shared-canvas `Stroke`.
pub fn stroke_points_in_brush_space(stroke: &Stroke, brush: &StrokeBrush) -> Vec<StrokePoint> {
    let Some(&p0) = stroke.points.first() else {
        return Vec::new();
    };
    let brush_per_local = f64::from(brush.authored_size) / stroke.width;
    let mut out = Vec::with_capacity(stroke.points.len());
    for (idx, p) in stroke.points.iter().enumerate() {
        let sample = stroke.samples.as_ref().and_then(|s| s.get(idx)).copied().unwrap_or_default();
        out.push(StrokePoint {
            x: (p[0] - p0[0]) * brush_per_local,
            y: (p[1] - p0[1]) * brush_per_local,
            pressure: sample.pressure,
            tilt_x: sample.tilt_x,
            tilt_y: sample.tilt_y,
            rotation: sample.rotation,
            wheel: sample.wheel,
            time: sample.time_ms,
        });
    }
    out
}

/// Conservative brush-space reach of a single dab at `phys_per_brush` / `brush_per_phys`.
pub(super) fn dab_reach_brush_params(brush: &StrokeBrush, assets: &PreparedAssets, d: &Dab, dual: bool, phys_per_brush: f32, brush_per_phys: f64) -> f64 {
    let sampled = if dual { assets.dual_tip.is_some() } else { assets.tip.is_some() };
    let hardness = if dual { brush.dual_brush.as_deref().map_or(1.0, |db| db.hardness) } else { brush.hardness };
    let aliased = brush.aliased && !dual;
    let reach = if sampled || (aliased && brush.square) {
        f64::from(d.radius) * std::f64::consts::SQRT_2
    } else if aliased {
        f64::from(d.radius)
    } else {
        let profile = ScaledTipProfile::new(d.radius, hardness, phys_per_brush);
        f64::from(profile.reach.max(d.radius))
    };
    reach + brush_per_phys
}

/// Rasterize one shared-canvas brush stroke clipped to `view` at `density`.
/// Returns `Ok(None)` when `stroke.brush` is `None` or the stroke is completely offscreen.
pub fn rasterize_world_stroke(stroke: &Stroke, view: &Viewport, density: f32, work: &mut u64, max_work: u64) -> Result<Option<RasterizedBrushStroke>> {
    rasterize_world_stroke_with_dab_cache(stroke, view, density, work, max_work, Some(global_stroke_dab_cache()))
}

/// Explicit dab-cache seam for [`rasterize_world_stroke`]: pass `Some(&cache)` for isolated
/// cached runs or `None` for the uncached/unchunked reference baseline.
pub fn rasterize_world_stroke_with_dab_cache(
    stroke: &Stroke,
    view: &Viewport,
    density: f32,
    work: &mut u64,
    max_work: u64,
    dab_cache: Option<&StrokeDabCache>,
) -> Result<Option<RasterizedBrushStroke>> {
    let Some(brush) = stroke.brush.as_deref() else {
        return Ok(None);
    };
    let xf = BrushTransform::new(stroke, brush, view, density)?;
    rasterize_with_transform(stroke, brush, xf, work, RasterizeOpts { max_work, allow_parallel: true, cancel: None, dab_cache })
}

/// Thumbnail/overview-only variant of [`rasterize_world_stroke`] allowing depth-0 zoom below
/// `MIN_ROOT_ZOOM`. Never use for interactive or wire-validated viewports.
pub fn rasterize_world_stroke_overview(stroke: &Stroke, view: &Viewport, density: f32, work: &mut u64, max_work: u64) -> Result<Option<RasterizedBrushStroke>> {
    let Some(brush) = stroke.brush.as_deref() else {
        return Ok(None);
    };
    let xf = BrushTransform::new_overview(stroke, brush, view, density)?;
    rasterize_with_transform(
        stroke,
        brush,
        xf,
        work,
        RasterizeOpts { max_work, allow_parallel: true, cancel: None, dab_cache: Some(global_stroke_dab_cache()) },
    )
}

/// Directly rasterize one brush stroke across the full `260×260` (`TILE_PHYSICAL`)
/// grid of a world-space LOD tile, supporting cooperative cancellation.
pub fn rasterize_world_stroke_in_tile(
    stroke: &Stroke,
    tile: photocraft_scene::spatial::TileKey,
    work: &mut u64,
    max_work: u64,
    allow_parallel: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Option<RasterizedBrushStroke>> {
    rasterize_world_stroke_in_tile_with_dab_cache(stroke, tile, work, max_work, allow_parallel, cancel, Some(global_stroke_dab_cache()))
}

/// Explicit dab-cache seam for [`rasterize_world_stroke_in_tile`]: pass `Some(&cache)` for
/// isolated cached runs or `None` for the uncached/unchunked reference baseline.
pub fn rasterize_world_stroke_in_tile_with_dab_cache(
    stroke: &Stroke,
    tile: photocraft_scene::spatial::TileKey,
    work: &mut u64,
    max_work: u64,
    allow_parallel: bool,
    cancel: Option<&AtomicBool>,
    dab_cache: Option<&StrokeDabCache>,
) -> Result<Option<RasterizedBrushStroke>> {
    let Some(brush) = stroke.brush.as_deref() else {
        return Ok(None);
    };
    let Some(xf) = BrushTransform::for_world_tile(stroke, brush, tile)? else {
        return Ok(None);
    };
    rasterize_with_transform(stroke, brush, xf, work, RasterizeOpts { max_work, allow_parallel, cancel, dab_cache })
}

/// Deterministic world-pixel hash in `[0, 1)` anchored to exact `i128` world-tile
/// pixel coordinates so adjacent tiles share identical dithering at their seams.
#[inline]
fn world_dither_noise(wx: i128, wy: i128, lod: u8) -> f32 {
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

/// Deterministic layer-salted world-pixel hash in `[0, 1)` anchored to exact `i128` world-tile
/// pixel coordinates so adjacent tiles on layer `layer` share identical dithering at their seams
/// while stacked layers remain statistically uncorrelated.
#[inline]
pub fn world_layer_dither_noise(wx: i128, wy: i128, lod: u8, layer: u8) -> f32 {
    let mut h = (wx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (wy as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= ((wx >> 64) as u64).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= ((wy >> 64) as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= u64::from(lod).wrapping_mul(0x517C_C1B7_2722_0A95) ^ DITHER_SALT;
    h ^= u64::from(layer).wrapping_add(1).wrapping_mul(0x2545_F491_4F6C_DD1D);
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    h ^= h >> 31;
    ((h >> 40) as f32) * (1.0 / 16_777_216.0)
}

/// Pack a `260×260` premultiplied `[f32; 4]` world tile into `260 * 260 * 4`
/// premultiplied `Rgba8Unorm` bytes with world-anchored seam-free dithering.
pub fn pack_world_tile_rgba8(tile: photocraft_scene::spatial::TileKey, pixels: &[[f32; 4]], aliased: bool) -> Vec<u8> {
    use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL};
    let side = TILE_PHYSICAL as usize;
    let mut out = vec![0u8; side * side * 4];
    let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    for (ly, (src_row, dst_row)) in pixels.chunks_exact(side).zip(out.chunks_exact_mut(side * 4)).take(side).enumerate() {
        let wy = base_wy.wrapping_add(ly as i128);
        for (lx, (px_val, slot)) in src_row.iter().zip(dst_row.as_chunks_mut::<4>().0.iter_mut()).enumerate() {
            if px_val[3] <= 0.0 {
                continue;
            }
            let d = if aliased {
                0.0
            } else {
                let wx = base_wx.wrapping_add(lx as i128);
                (world_dither_noise(wx, wy, tile.lod) - 0.5) / 255.0
            };
            let a = ((px_val[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8;
            slot[0] = (((px_val[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[1] = (((px_val[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[2] = (((px_val[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[3] = a;
        }
    }
    out
}

/// Pack an isolated `260×260` premultiplied `[f32; 4]` per-layer tile into premultiplied
/// `Rgba8Unorm` bytes with layer-salted world-anchored dithering.
/// Transparent pixels (`px[3] <= 0.0`) remain exact `[0, 0, 0, 0]`, `rgb <= a` is enforced,
/// and `None` is returned when all `260×260` pixels quantize to `alpha == 0`.
pub fn pack_world_layer_tile_rgba8(tile: photocraft_scene::spatial::TileKey, layer: u8, pixels: &[[f32; 4]], aliased: bool) -> Option<Vec<u8>> {
    use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL};
    let side = TILE_PHYSICAL as usize;
    let mut out = vec![0u8; side * side * 4];
    let mut any_nonzero = false;
    let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    for (ly, (src_row, dst_row)) in pixels.chunks_exact(side).zip(out.chunks_exact_mut(side * 4)).take(side).enumerate() {
        let wy = base_wy.wrapping_add(ly as i128);
        for (lx, (px_val, slot)) in src_row.iter().zip(dst_row.as_chunks_mut::<4>().0.iter_mut()).enumerate() {
            if px_val[3] <= 0.0 {
                continue;
            }
            let d = if aliased {
                0.0
            } else {
                let wx = base_wx.wrapping_add(lx as i128);
                (world_layer_dither_noise(wx, wy, tile.lod, layer) - 0.5) / 255.0
            };
            let a = ((px_val[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8;
            if a == 0 {
                continue;
            }
            any_nonzero = true;
            slot[0] = (((px_val[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[1] = (((px_val[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[2] = (((px_val[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
            slot[3] = a;
        }
    }
    any_nonzero.then_some(out)
}

#[cfg(test)]
pub(super) fn generate_capped_dabs(
    generator: &mut DabGenerator,
    points: &[photocraft_paint::StrokePoint],
    cancel: Option<&AtomicBool>,
) -> Option<(Vec<Dab>, Vec<Dab>)> {
    generate_capped_dabs_with_hook(generator, points, cancel, |_| {})
}

pub(super) fn generate_capped_dabs_with_hook(
    generator: &mut DabGenerator,
    points: &[photocraft_paint::StrokePoint],
    cancel: Option<&AtomicBool>,
    mut on_chunk: impl FnMut(usize),
) -> Option<(Vec<Dab>, Vec<Dab>)> {
    let mut dabs = Vec::new();
    let mut duals = Vec::new();
    let mut chunk_dabs = Vec::new();
    let mut chunk_duals = Vec::new();
    let append_capped = |chunk_dabs: &mut Vec<Dab>, chunk_duals: &mut Vec<Dab>, dabs: &mut Vec<Dab>, duals: &mut Vec<Dab>| {
        let remaining = MAX_STROKE_DABS.saturating_sub(dabs.len());
        if chunk_dabs.len() > remaining {
            chunk_dabs.truncate(remaining);
        }
        dabs.append(chunk_dabs);
        let dual_cap = MAX_STROKE_DABS.saturating_sub(dabs.len());
        if duals.len() > dual_cap {
            duals.truncate(dual_cap);
            chunk_duals.clear();
        } else {
            let add_duals = dual_cap - duals.len();
            if chunk_duals.len() > add_duals {
                chunk_duals.truncate(add_duals);
            }
            duals.append(chunk_duals);
        }
    };
    for (chunk_idx, chunk) in points.chunks(64).enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return None;
        }
        chunk_dabs.clear();
        chunk_duals.clear();
        generator.push(chunk, &mut chunk_dabs, &mut chunk_duals);
        append_capped(&mut chunk_dabs, &mut chunk_duals, &mut dabs, &mut duals);
        on_chunk(chunk_idx);
        if dabs.len() >= MAX_STROKE_DABS {
            break;
        }
    }
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return None;
    }
    if dabs.len() < MAX_STROKE_DABS {
        chunk_dabs.clear();
        chunk_duals.clear();
        generator.finish(&mut chunk_dabs, &mut chunk_duals);
        append_capped(&mut chunk_dabs, &mut chunk_duals, &mut dabs, &mut duals);
    }
    Some((dabs, duals))
}

struct RasterizeOpts<'a> {
    max_work: u64,
    allow_parallel: bool,
    cancel: Option<&'a AtomicBool>,
    dab_cache: Option<&'a StrokeDabCache>,
}

fn rasterize_with_transform(
    stroke: &Stroke,
    brush: &StrokeBrush,
    xf: BrushTransform,
    work: &mut u64,
    opts: RasterizeOpts<'_>,
) -> Result<Option<RasterizedBrushStroke>> {
    let RasterizeOpts { max_work, allow_parallel, cancel, dab_cache } = opts;
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(None);
    }
    let assets = prepare_assets(brush)?;
    let Some(resolved) = resolve_stroke_dabs(stroke, brush, dab_cache, cancel) else {
        return Ok(None);
    };

    let query_rect = xf.query_brush_rect();
    if let ResolvedStrokeDabs::Cached(ref cached) = resolved
        && let Some(qrect) = query_rect
        && !rects_intersect(cached.dabs_aabb, qrect)
    {
        return Ok(None);
    }

    let ctx = StrokeRenderCtx::new(stroke, brush, assets, xf);
    let mut prepared = Vec::new();
    let mut stroke_samples = 0u64;
    let mut bucket_entries = 0u64;
    const MAX_BUCKET_ENTRIES: u64 = 16_777_216;
    let mut min_tx = u32::MAX;
    let mut max_tx = 0u32;
    let mut min_ty = u32::MAX;
    let mut max_ty = 0u32;
    let mut dab_step = 0usize;

    let mut process_dab = |d: &Dab, dual: bool| -> Result<bool> {
        if (dab_step & 15) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        dab_step += 1;
        let Some(pd) = ctx.prepare_dab(d, dual) else {
            return Ok(true);
        };
        let t0x = pd.x0 / WORLD_BRUSH_TILE;
        let t1x = (pd.x1 - 1) / WORLD_BRUSH_TILE;
        let t0y = pd.y0 / WORLD_BRUSH_TILE;
        let t1y = (pd.y1 - 1) / WORLD_BRUSH_TILE;
        let tile_count = u64::from(t1x - t0x + 1).saturating_mul(u64::from(t1y - t0y + 1));
        bucket_entries = bucket_entries.saturating_add(tile_count);
        if work.saturating_add(bucket_entries) > max_work || bucket_entries > MAX_BUCKET_ENTRIES {
            return Err(err("World brush render budget reached; choose a closer view or smaller output"));
        }
        stroke_samples = stroke_samples.saturating_add(pd.samples());
        min_tx = min_tx.min(t0x);
        max_tx = max_tx.max(t1x);
        min_ty = min_ty.min(t0y);
        max_ty = max_ty.max(t1y);
        prepared.push(pd);
        Ok(true)
    };

    match &resolved {
        ResolvedStrokeDabs::Cached(cached) => {
            let mut emitted_total = 0usize;
            for (chunk_idx, chunk) in cached.dabs.chunks(DAB_CHUNK).enumerate() {
                if (chunk_idx & 15) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Ok(None);
                }
                let remaining = MAX_STROKE_DABS.saturating_sub(emitted_total);
                if remaining == 0 {
                    break;
                }
                let take_len = chunk.len().min(remaining);
                emitted_total += take_len;
                if let Some(qrect) = query_rect
                    && let Some(&caabb) = cached.chunk_aabbs.get(chunk_idx)
                    && !rects_intersect(caabb, qrect)
                {
                    continue;
                }
                for d in chunk.get(..take_len).unwrap_or_default() {
                    if !process_dab(d, false)? {
                        return Ok(None);
                    }
                }
            }
            for (chunk_idx, chunk) in cached.duals.chunks(DAB_CHUNK).enumerate() {
                if (chunk_idx & 15) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Ok(None);
                }
                let remaining = MAX_STROKE_DABS.saturating_sub(emitted_total);
                if remaining == 0 {
                    break;
                }
                let take_len = chunk.len().min(remaining);
                emitted_total += take_len;
                if let Some(qrect) = query_rect
                    && let Some(&caabb) = cached.dual_chunk_aabbs.get(chunk_idx)
                    && !rects_intersect(caabb, qrect)
                {
                    continue;
                }
                for d in chunk.get(..take_len).unwrap_or_default() {
                    if !process_dab(d, true)? {
                        return Ok(None);
                    }
                }
            }
        }
        ResolvedStrokeDabs::Direct { dabs, duals } => {
            for (d, dual) in dabs.iter().map(|d| (d, false)).chain(duals.iter().map(|d| (d, true))).take(MAX_STROKE_DABS) {
                if !process_dab(d, dual)? {
                    return Ok(None);
                }
            }
        }
    }

    if prepared.is_empty() || min_tx > max_tx || min_ty > max_ty {
        return Ok(None);
    }

    let grid_w = (max_tx - min_tx + 1) as usize;
    let grid_h = (max_ty - min_ty + 1) as usize;
    let grid_len = grid_w.checked_mul(grid_h).ok_or_else(|| err("Brush tile grid overflow"))?;
    let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); grid_len];
    for (idx, pd) in prepared.iter().enumerate() {
        let t0x = pd.x0 / WORLD_BRUSH_TILE;
        let t1x = (pd.x1 - 1) / WORLD_BRUSH_TILE;
        let t0y = pd.y0 / WORLD_BRUSH_TILE;
        let t1y = (pd.y1 - 1) / WORLD_BRUSH_TILE;
        let idx_u32 = idx as u32;
        for ty in t0y..=t1y {
            let row = (ty - min_ty) as usize * grid_w;
            for tx in t0x..=t1x {
                if let Some(slot) = buckets.get_mut(row + (tx - min_tx) as usize) {
                    slot.push(idx_u32);
                }
            }
        }
    }

    let jobs: Vec<(u32, u32, Vec<u32>)> = buckets
        .into_iter()
        .enumerate()
        .filter_map(|(i, list)| {
            if list.is_empty() {
                None
            } else {
                let tx = min_tx + (i % grid_w) as u32;
                let ty = min_ty + (i / grid_w) as u32;
                Some((tx, ty, list))
            }
        })
        .collect();

    let shared_work = AtomicU64::new(*work);
    let budget_exceeded = AtomicBool::new(false);

    let run_tile = |(tx, ty, list): &(u32, u32, Vec<u32>)| -> Option<BrushTile> {
        let mut tile = AccumTile::new(ctx.wet, ctx.per_dab_color, ctx.has_dual);
        let mut local_work = 0u64;
        for (step, &idx) in list.iter().enumerate() {
            if budget_exceeded.load(Ordering::Relaxed) {
                return None;
            }
            if (step & 15) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return None;
            }
            if let Some(pd) = prepared.get(idx as usize) {
                let charged = accumulate_dab_on_tile(&mut tile, &ctx, *tx, *ty, pd);
                local_work = local_work.saturating_add(charged);
                if local_work >= 4096 {
                    let prev = shared_work.fetch_add(local_work, Ordering::Relaxed);
                    let total = prev.saturating_add(local_work);
                    local_work = 0;
                    if total > max_work {
                        budget_exceeded.store(true, Ordering::Relaxed);
                        return None;
                    }
                }
            }
        }
        if local_work > 0 {
            let prev = shared_work.fetch_add(local_work, Ordering::Relaxed);
            if prev.saturating_add(local_work) > max_work {
                budget_exceeded.store(true, Ordering::Relaxed);
                return None;
            }
        }
        finalize_single_tile(&ctx, *tx, *ty, &tile)
    };

    #[cfg(not(target_arch = "wasm32"))]
    let tiles: Vec<BrushTile> = if allow_parallel && jobs.len() >= PARALLEL_TILE_THRESHOLD && stroke_samples >= PARALLEL_SAMPLE_THRESHOLD {
        jobs.par_iter().filter_map(run_tile).collect()
    } else {
        jobs.iter().filter_map(run_tile).collect()
    };
    #[cfg(target_arch = "wasm32")]
    let tiles: Vec<BrushTile> = {
        let _ = allow_parallel;
        jobs.iter().filter_map(run_tile).collect()
    };

    *work = shared_work.load(Ordering::Relaxed);
    if budget_exceeded.load(Ordering::Relaxed) || *work > max_work {
        return Err(err("World brush render budget reached; choose a closer view or smaller output"));
    }

    if tiles.is_empty() || cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Ok(None);
    }
    Ok(Some(RasterizedBrushStroke {
        mode: blend_mode_to_paint(brush.mode),
        behind: brush.behind && !stroke.erase,
        erase: stroke.erase,
        aliased: brush.aliased,
        phys_w: xf.phys_w,
        phys_h: xf.phys_h,
        tiles,
    }))
}

/// Composite one finalized `RasterizedBrushStroke` onto a premultiplied `[f32; 4]`
/// device layer buffer (`width × height` in physical pixels).
///
/// When `preserve_alpha` is `true`, enforces Lock Transparent Pixels (`source-atop` in
/// premultiplied space: skips `dst[3] <= 1e-6`, leaves `dst[3]` unchanged, `behind` is a no-op).
/// Specialized via `const PRESERVE_ALPHA` so `preserve_alpha == false` has zero branch overhead.
pub fn composite_brush_onto_layer(raster: &RasterizedBrushStroke, layer: &mut [[f32; 4]], width: u32, preserve_alpha: bool, touch: impl FnMut(usize)) {
    if preserve_alpha {
        if raster.behind || raster.erase {
            return;
        }
        composite_brush_onto_layer_inner::<true>(raster, layer, width, touch);
    } else {
        composite_brush_onto_layer_inner::<false>(raster, layer, width, touch);
    }
}

fn composite_brush_onto_layer_inner<const PRESERVE_ALPHA: bool>(
    raster: &RasterizedBrushStroke,
    layer: &mut [[f32; 4]],
    width: u32,
    mut touch: impl FnMut(usize),
) {
    let stride = WORLD_BRUSH_TILE as usize;
    let w = width as usize;
    let direct_premul = raster.is_direct_premul();
    for tile in &raster.tiles {
        if let Some((src, k)) = tile.uniform_pixel {
            if direct_premul && src[3] <= 0.0 {
                continue;
            }
            if !direct_premul && k <= 0.0 {
                continue;
            }
            for ly in 0..tile.height as usize {
                let py = tile.y0 as usize + ly;
                let row_base = py.saturating_mul(w);
                for lx in 0..tile.width as usize {
                    let idx = row_base + tile.x0 as usize + lx;
                    let Some(dst) = layer.get_mut(idx) else { continue };
                    if PRESERVE_ALPHA && dst[3] <= 1e-6 {
                        continue;
                    }
                    touch(idx);
                    composite_single_brush_pixel(raster, direct_premul, src, k, PRESERVE_ALPHA, dst);
                }
            }
            continue;
        }
        for ly in 0..tile.height as usize {
            let py = tile.y0 as usize + ly;
            let row_base = py.saturating_mul(w);
            for lx in 0..tile.width as usize {
                let ti = ly * stride + lx;
                let idx = row_base + tile.x0 as usize + lx;
                if direct_premul {
                    let Some(&src) = tile.pixels.get(ti) else { continue };
                    if src[3] <= 0.0 {
                        continue;
                    }
                    let Some(dst) = layer.get_mut(idx) else { continue };
                    if PRESERVE_ALPHA && dst[3] <= 1e-6 {
                        continue;
                    }
                    touch(idx);
                    composite_single_brush_pixel(raster, true, src, 0.0, PRESERVE_ALPHA, dst);
                } else {
                    let k = tile.mask.get(ti).copied().unwrap_or(0.0);
                    if k <= 0.0 {
                        continue;
                    }
                    let Some(&src_straight) = tile.pixels.get(ti) else { continue };
                    let Some(dst) = layer.get_mut(idx) else { continue };
                    if PRESERVE_ALPHA && dst[3] <= 1e-6 {
                        continue;
                    }
                    touch(idx);
                    composite_single_brush_pixel(raster, false, src_straight, k, PRESERVE_ALPHA, dst);
                }
            }
        }
    }
}

#[inline]
fn composite_single_brush_pixel(raster: &RasterizedBrushStroke, direct_premul: bool, src: [f32; 4], k: f32, preserve_alpha: bool, dst: &mut [f32; 4]) {
    if preserve_alpha {
        let dst_a = dst[3].clamp(0.0, 1.0);
        if dst_a <= 1e-6 || raster.behind || raster.erase {
            return;
        }
        if direct_premul {
            // Premultiplied source-atop without dividing by `dst[3]`:
            // `src` is already `[Cs * eff_a, eff_a]`, `dst` is `[Cb * dst_a, dst_a]`.
            let keep = (1.0 - src[3]).clamp(0.0, 1.0);
            for ch in 0..3 {
                dst[ch] = (src[ch] * dst_a + dst[ch] * keep).clamp(0.0, dst_a);
            }
        } else {
            let inv_a = 1.0 / dst_a;
            let dst_straight = [(dst[0] * inv_a).clamp(0.0, 1.0), (dst[1] * inv_a).clamp(0.0, 1.0), (dst[2] * inv_a).clamp(0.0, 1.0), dst_a];
            let out = photocraft_color::blend::composite_atop(raster.mode, dst_straight, src, k);
            *dst = [(out[0] * dst_a).clamp(0.0, dst_a), (out[1] * dst_a).clamp(0.0, dst_a), (out[2] * dst_a).clamp(0.0, dst_a), dst_a];
        }
        return;
    }
    if direct_premul {
        if raster.erase {
            let keep = (1.0 - src[3]).clamp(0.0, 1.0);
            for ch in dst.iter_mut() {
                *ch *= keep;
            }
        } else if raster.behind {
            let keep = (1.0 - dst[3]).clamp(0.0, 1.0);
            for ch in 0..4 {
                dst[ch] = (dst[ch] + src[ch] * keep).clamp(0.0, 1.0);
            }
        } else {
            let keep = (1.0 - src[3]).clamp(0.0, 1.0);
            for ch in 0..4 {
                dst[ch] = (src[ch] + dst[ch] * keep).clamp(0.0, 1.0);
            }
        }
    } else {
        let dst_straight = if dst[3] > 1e-6 {
            [(dst[0] / dst[3]).clamp(0.0, 1.0), (dst[1] / dst[3]).clamp(0.0, 1.0), (dst[2] / dst[3]).clamp(0.0, 1.0), dst[3].clamp(0.0, 1.0)]
        } else {
            [0.0; 4]
        };
        let out = photocraft_color::blend::composite(raster.mode, dst_straight, src, k);
        let a = out[3].clamp(0.0, 1.0);
        *dst = [(out[0] * a).clamp(0.0, 1.0), (out[1] * a).clamp(0.0, 1.0), (out[2] * a).clamp(0.0, 1.0), a];
    }
}

/// Fast UI-thread live-stroke compositing onto an already-rendered premultiplied `260×260` RGBA8
/// world tile (`~0.1 ms` vs rasterizing committed strokes). Exact (within 8-bit base quantization)
/// for associative `SrcOver` and shared-paper `Erase` (`lerp(base, WHITE, e)`) strokes regardless
/// of author `DeviceId`, and provides immediate non-blocking visual feedback while background
/// `WarmSplitBands` prepares exact multi-band transparent-layer caches on cold non-`SrcOver` tiles.
pub fn composite_brush_onto_rgba8_tile(
    tile_key: photocraft_scene::spatial::TileKey,
    raster: &RasterizedBrushStroke,
    base_rgba8: &[u8],
    all_aliased: bool,
) -> Vec<u8> {
    use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL};
    let side = TILE_PHYSICAL as usize;
    let byte_len = side * side * 4;
    let mut out = if base_rgba8.len() == byte_len { base_rgba8.to_vec() } else { vec![255u8; byte_len] };
    if raster.tiles.is_empty() {
        return out;
    }
    let stride = WORLD_BRUSH_TILE as usize;
    let direct_premul = raster.is_direct_premul();
    let base_wx = tile_key.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile_key.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let blend_px = |px: usize, py: usize, src: [f32; 4], k: f32, out: &mut [u8]| {
        if px >= side || py >= side {
            return;
        }
        let off = (py * side + px) * 4;
        let Some(slot) = out.get_mut(off..off + 4) else {
            return;
        };
        let mut dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(slot[3]) / 255.0];
        if raster.erase {
            let e = (if direct_premul { src[3] } else { k * src[3] }).clamp(0.0, 1.0);
            if e <= 0.0 {
                return;
            }
            let inv = 1.0 - e;
            for ch in &mut dst {
                *ch = (*ch * inv + e).clamp(0.0, 1.0);
            }
        } else if direct_premul {
            let keep = (1.0 - src[3]).clamp(0.0, 1.0);
            for ch in 0..4 {
                dst[ch] = (src[ch] + dst[ch] * keep).clamp(0.0, 1.0);
            }
        } else {
            composite_single_brush_pixel(raster, false, src, k, false, &mut dst);
        }
        let d = if all_aliased {
            0.0
        } else {
            let wx = base_wx.wrapping_add(px as i128);
            let wy = base_wy.wrapping_add(py as i128);
            (world_dither_noise(wx, wy, tile_key.lod) - 0.5) / 255.0
        };
        let a = ((dst[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8;
        slot[0] = (((dst[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[1] = (((dst[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[2] = (((dst[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[3] = a;
    };
    for tile in &raster.tiles {
        if let Some((src, k)) = tile.uniform_pixel {
            if (direct_premul && src[3] <= 0.0) || (!direct_premul && k <= 0.0) {
                continue;
            }
            for ly in 0..tile.height as usize {
                let py = tile.y0 as usize + ly;
                for lx in 0..tile.width as usize {
                    blend_px(tile.x0 as usize + lx, py, src, k, &mut out);
                }
            }
            continue;
        }
        for ly in 0..tile.height as usize {
            let py = tile.y0 as usize + ly;
            for lx in 0..tile.width as usize {
                let ti = ly * stride + lx;
                if direct_premul {
                    let Some(&src) = tile.pixels.get(ti) else { continue };
                    if src[3] <= 0.0 {
                        continue;
                    }
                    blend_px(tile.x0 as usize + lx, py, src, 0.0, &mut out);
                } else {
                    let k = tile.mask.get(ti).copied().unwrap_or(0.0);
                    if k <= 0.0 {
                        continue;
                    }
                    let Some(&src) = tile.pixels.get(ti) else { continue };
                    blend_px(tile.x0 as usize + lx, py, src, k, &mut out);
                }
            }
        }
    }
    out
}

/// Fast UI-thread live-stroke compositing onto an isolated transparent premultiplied `260×260`
/// RGBA8 per-layer tile (`None` base = transparent `[0, 0, 0, 0]`).
/// Handles Normal, Erase, Behind, Dissolve, `preserve_alpha` (Lock Transparent Pixels), and all
/// brush blend modes directly on Layer `layer` without touching any other layer or split bands.
/// Returns `None` when the resulting tile is completely transparent (`all alpha == 0`).
pub fn composite_brush_onto_layer_rgba8_tile(
    tile_key: photocraft_scene::spatial::TileKey,
    layer: u8,
    raster: &RasterizedBrushStroke,
    base_rgba8: Option<&[u8]>,
    preserve_alpha: bool,
    all_aliased: bool,
) -> Option<Vec<u8>> {
    use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL};
    let side = TILE_PHYSICAL as usize;
    let byte_len = side * side * 4;
    let valid_base = base_rgba8.filter(|b| b.len() == byte_len);
    if valid_base.is_none() && (raster.tiles.is_empty() || raster.erase || preserve_alpha) {
        return None;
    }
    if raster.tiles.is_empty() || (preserve_alpha && (raster.behind || raster.erase)) {
        return valid_base.and_then(|b| b.as_chunks::<4>().0.iter().any(|p| p[3] > 0).then(|| b.to_vec()));
    }
    let mut out = match valid_base {
        Some(b) => b.to_vec(),
        None => vec![0u8; byte_len],
    };
    let stride = WORLD_BRUSH_TILE as usize;
    let direct_premul = raster.is_direct_premul();
    let base_wx = tile_key.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let base_wy = tile_key.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
    let blend_px = |px: usize, py: usize, src: [f32; 4], k: f32, out: &mut [u8]| {
        if px >= side || py >= side {
            return;
        }
        let off = (py * side + px) * 4;
        let Some(slot) = out.get_mut(off..off + 4) else {
            return;
        };
        let orig_a = slot[3];
        if preserve_alpha && orig_a == 0 {
            return;
        }
        let mut dst = [f32::from(slot[0]) / 255.0, f32::from(slot[1]) / 255.0, f32::from(slot[2]) / 255.0, f32::from(orig_a) / 255.0];
        composite_single_brush_pixel(raster, direct_premul, src, k, preserve_alpha, &mut dst);
        if dst[3] <= 0.0 {
            slot.copy_from_slice(&[0, 0, 0, 0]);
            return;
        }
        let d = if all_aliased {
            0.0
        } else {
            let wx = base_wx.wrapping_add(px as i128);
            let wy = base_wy.wrapping_add(py as i128);
            (world_layer_dither_noise(wx, wy, tile_key.lod, layer) - 0.5) / 255.0
        };
        let a = if preserve_alpha { orig_a } else { ((dst[3] + d).clamp(0.0, 1.0) * 255.0).round() as u8 };
        if a == 0 {
            slot.copy_from_slice(&[0, 0, 0, 0]);
            return;
        }
        slot[0] = (((dst[0] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[1] = (((dst[1] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[2] = (((dst[2] + d).clamp(0.0, 1.0) * 255.0).round() as u8).min(a);
        slot[3] = a;
    };
    for tile in &raster.tiles {
        if let Some((src, k)) = tile.uniform_pixel {
            if (direct_premul && src[3] <= 0.0) || (!direct_premul && k <= 0.0) {
                continue;
            }
            for ly in 0..tile.height as usize {
                let py = tile.y0 as usize + ly;
                for lx in 0..tile.width as usize {
                    blend_px(tile.x0 as usize + lx, py, src, k, &mut out);
                }
            }
            continue;
        }
        for ly in 0..tile.height as usize {
            let py = tile.y0 as usize + ly;
            for lx in 0..tile.width as usize {
                let ti = ly * stride + lx;
                if direct_premul {
                    let Some(&src) = tile.pixels.get(ti) else { continue };
                    if src[3] <= 0.0 {
                        continue;
                    }
                    blend_px(tile.x0 as usize + lx, py, src, 0.0, &mut out);
                } else {
                    let k = tile.mask.get(ti).copied().unwrap_or(0.0);
                    if k <= 0.0 {
                        continue;
                    }
                    let Some(&src) = tile.pixels.get(ti) else { continue };
                    blend_px(tile.x0 as usize + lx, py, src, k, &mut out);
                }
            }
        }
    }
    out.as_chunks::<4>().0.iter().any(|p| p[3] > 0).then_some(out)
}
