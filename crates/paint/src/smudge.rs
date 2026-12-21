//! Clean-room Krita-style Color Smudge / Blender engine.
//!
//! All blending, sampling, smearing, and Gaussian blur run in **premultiplied linear/working
//! RGBA (`[f32; 4]`)** so blending into or out of transparent pixels never introduces dark fringes
//! and smoothly spreads or attenuates alpha.
//!
//! Three modes share the same dab/tip/texture pipeline:
//! - [`SmudgeMode::Dulling`]: samples a radius-weighted premultiplied average around the dab
//!   centre, mixes with the carried pickup color by `smudge_length`, optionally mixes foreground
//!   color by `color_rate`, and stamps uniformly through the brush tip + texture mask.
//! - [`SmudgeMode::Smearing`]: carries a premultiplied 2D pixel patch in tip-local coordinates
//!   (rotating with brush direction / angle), optionally softens fresh pickups proportional to
//!   `smudge_radius`, drags paint by `smudge_length`, optionally mixes foreground color by
//!   `color_rate`, and stamps through arbitrary tips (flat knife, chalk, multi-bristle rake,
//!   textures).
//! - [`SmudgeMode::Blur`]: local premultiplied separable Gaussian / 3-pass box blur with scalable
//!   `sigma` proportional to `dab.radius * smudge_radius.max(0.1)` (not capped at 4 px), combined
//!   with gentle dulling (`smudge_length`) and stamped through the brush tip mask.
//!
//! Two APIs sit over the same core math:
//! 1. [`SmudgeCanvas`] + [`SmudgeSession`]: incremental live streaming on a bounded premultiplied
//!    RGBA `[f32; 4]` buffer with per-pixel `touched_mask`, dirty-rect tracking, zero per-dab
//!    full-buffer scans, and tightly cropped `PatchKind::Blend` extraction
//!    (`out = dst * (1 - m) + patch_premul * m`).
//! 2. [`apply_smudge_stroke`] / [`apply_smudge_stroke_masked`]: depth- and colour-general
//!    (`Surface` via `to_rgba` / `from_rgba_into`) document/Workroom API supporting active-layer
//!    and `sample_all_layers` (`sample_source: Option<&Surface>`).

use photocraft_geom::Rect;
use photocraft_raster::{Surface, from_rgba_into, to_rgba};
use serde::{Deserialize, Serialize};

use crate::brush::BrushSettings;
use crate::dynamics::DabGenerator;
use crate::render::{BrushContext, texture_combine};
use crate::retouch::alpha_index;
use crate::{Dab, Stroke, StrokePoint};

/// Maximum side (in texels) of the carried 2D patch for [`SmudgeMode::Smearing`].
const MAX_SMEAR_SIDE: usize = 192;
/// Maximum local blur sigma (in pixels) for [`SmudgeMode::Blur`].
const MAX_BLUR_SIGMA: f32 = 128.0;
/// Maximum pixels allocated by the document-surface [`apply_smudge_stroke`] helper (8192²).
const MAX_SURFACE_PIXELS: u64 = 67_108_864;
/// Maximum canvas pixels admitted by [`SmudgeCanvas::filled`].
const MAX_CANVAS_PIXELS: usize = 67_108_864;

/// How the Color Smudge / Blender engine samples and deposits canvas paint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SmudgeMode {
    Blur,
    #[default]
    Dulling,
    Smearing,
}

/// Parameters controlling Color Smudge / Blender strokes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SmudgeSettings {
    pub mode: SmudgeMode,
    /// 0.0..=1.0: carried pickup persistence vs freshly sampled canvas.
    pub smudge_length: f32,
    /// 0.0..=1.0: sampling/blur radius scale relative to brush radius.
    pub smudge_radius: f32,
    /// 0.0..=1.0: fraction of foreground color mixed into each dab (0.0 for pure blenders).
    pub color_rate: f32,
    /// Optional 0.0..=1.0 Gaussian blur strength in [`SmudgeMode::Blur`] (`None` derives from
    /// `smudge_length` for backward compatibility with legacy brushes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blur_strength: Option<f32>,
    /// Sample all visible layers instead of only the active layer.
    pub sample_all_layers: bool,
}

impl Default for SmudgeSettings {
    fn default() -> Self {
        Self { mode: SmudgeMode::Dulling, smudge_length: 0.72, smudge_radius: 0.45, color_rate: 0.0, blur_strength: None, sample_all_layers: false }
    }
}

impl SmudgeSettings {
    /// Return a copy with all floating-point parameters finite and clamped to `0.0..=1.0`.
    pub fn sanitized(self) -> Self {
        let def = Self::default();
        let unit = |v: f32, fallback: f32| if v.is_nan() { fallback } else { v.clamp(0.0, 1.0) };
        let blur_strength = self.blur_strength.and_then(|v| if v.is_nan() { None } else { Some(v.clamp(0.0, 1.0)) });
        Self {
            mode: self.mode,
            smudge_length: unit(self.smudge_length, def.smudge_length),
            smudge_radius: unit(self.smudge_radius, def.smudge_radius),
            color_rate: unit(self.color_rate, def.color_rate),
            blur_strength,
            sample_all_layers: self.sample_all_layers,
        }
    }

    /// Effective Gaussian blur strength (`0.0..=1.0`) for [`SmudgeMode::Blur`], deriving from
    /// `smudge_length` when `blur_strength` is `None`.
    #[inline]
    pub fn effective_blur_strength(&self) -> f32 {
        let raw = self.blur_strength.unwrap_or(self.smudge_length);
        if raw.is_nan() { 0.0 } else { raw.clamp(0.0, 1.0) }
    }
}

/// Convert straight RGBA `[r, g, b, a]` into premultiplied RGBA `[r*a, g*a, b*a, a]`.
#[inline]
pub fn premultiply_rgba(straight: [f32; 4]) -> [f32; 4] {
    let a = if straight[3].is_finite() { straight[3].clamp(0.0, 1.0) } else { 0.0 };
    if a <= 0.0 {
        return [0.0; 4];
    }
    let ch = |v: f32| if v.is_finite() { v * a } else { 0.0 };
    [ch(straight[0]), ch(straight[1]), ch(straight[2]), a]
}

/// Convert premultiplied RGBA `[r*a, g*a, b*a, a]` back to straight RGBA `[r, g, b, a]`.
#[inline]
pub fn unpremultiply_rgba(premul: [f32; 4]) -> [f32; 4] {
    let a = if premul[3].is_finite() { premul[3].clamp(0.0, 1.0) } else { 0.0 };
    if a <= 1e-6 {
        return [0.0; 4];
    }
    let inv = 1.0 / a;
    let ch = |v: f32| if v.is_finite() { v * inv } else { 0.0 };
    [ch(premul[0]), ch(premul[1]), ch(premul[2]), a]
}

#[inline]
fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let s = 1.0 - t;
    [a[0] * s + b[0] * t, a[1] * s + b[1] * t, a[2] * s + b[2] * t, a[3] * s + b[3] * t]
}

#[inline]
fn quantize_u8(v: f32) -> u8 {
    if !v.is_finite() {
        return 0;
    }
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

#[inline]
fn quantize_premul_rgba8(p: [f32; 4]) -> [u8; 4] {
    let a = quantize_u8(p[3]);
    let r = quantize_u8(p[0]).min(a);
    let g = quantize_u8(p[1]).min(a);
    let b = quantize_u8(p[2]).min(a);
    [r, g, b, a]
}

/// Persistence per dab so dragging distance is consistent across brush spacing.
#[inline]
fn dab_persistence(smudge_length: f32, spacing: f32) -> f32 {
    let len = smudge_length.clamp(0.0, 1.0);
    if len <= 0.0 {
        return 0.0;
    }
    if len >= 1.0 {
        return 1.0;
    }
    let step_scale = (spacing.clamp(0.01, 4.0) / 0.25).clamp(0.05, 4.0);
    len.powf(step_scale)
}

/// Per-dab blend fraction normalized against spacing.
#[inline]
fn per_dab_rate(target: f32, spacing: f32, min_exp: f32) -> f32 {
    let t = target.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let exp = (spacing.clamp(0.01, 4.0) / 0.25).clamp(min_exp, 4.0);
    1.0 - (1.0 - t).powf(exp)
}

/// Scalable Gaussian blur sigma for [`SmudgeMode::Blur`] (unconstrained by Photoshop's 4 px cap).
#[inline]
pub fn blur_sigma(dab_radius: f32, smudge_radius: f32) -> f32 {
    let r = if dab_radius.is_finite() { dab_radius.max(0.5) } else { 0.5 };
    let sr = if smudge_radius.is_finite() { smudge_radius.clamp(0.0, 1.0).max(0.1) } else { 0.1 };
    (r * sr * 0.45).clamp(0.75, MAX_BLUR_SIGMA)
}

/// A bounded premultiplied RGBA `[f32; 4]` working canvas in document/tile coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct SmudgeCanvas {
    rect: Rect,
    pixels: Vec<[f32; 4]>,
}

impl SmudgeCanvas {
    /// Wrap an existing premultiplied RGBA `[f32; 4]` buffer covering `rect`.
    /// Returns `None` if `rect` is empty or `premul_rgba.len() != width * height`.
    pub fn new(rect: Rect, premul_rgba: Vec<[f32; 4]>) -> Option<Self> {
        if rect.is_empty() {
            return None;
        }
        let expected = (rect.width() as usize).checked_mul(rect.height() as usize)?;
        if premul_rgba.len() != expected {
            return None;
        }
        Some(Self { rect, pixels: premul_rgba })
    }

    /// Create a canvas filled with one premultiplied RGBA colour.
    pub fn filled(rect: Rect, premul_color: [f32; 4]) -> Option<Self> {
        if rect.is_empty() {
            return None;
        }
        let len = (rect.width() as usize).checked_mul(rect.height() as usize)?;
        if len > MAX_CANVAS_PIXELS {
            return None;
        }
        Some(Self { rect, pixels: vec![premul_color; len] })
    }

    /// Create from straight RGBA `[f32; 4]` pixels covering `rect`.
    pub fn from_straight_rgba(rect: Rect, straight_rgba: &[[f32; 4]]) -> Option<Self> {
        if rect.is_empty() {
            return None;
        }
        let expected = (rect.width() as usize).checked_mul(rect.height() as usize)?;
        if straight_rgba.len() != expected {
            return None;
        }
        let pixels = straight_rgba.iter().map(|&p| premultiply_rgba(p)).collect();
        Some(Self { rect, pixels })
    }

    /// Create from premultiplied RGBA8 bytes (`4 * width * height`) covering `rect`.
    pub fn from_premul_rgba8(rect: Rect, premul_rgba8: &[u8]) -> Option<Self> {
        if rect.is_empty() {
            return None;
        }
        let expected = (rect.width() as usize).checked_mul(rect.height() as usize)?;
        let expected_bytes = expected.checked_mul(4)?;
        if premul_rgba8.len() != expected_bytes {
            return None;
        }
        let mut pixels = Vec::with_capacity(expected);
        for c in premul_rgba8.as_chunks::<4>().0 {
            let a = f32::from(c[3]) / 255.0;
            pixels.push([(f32::from(c[0]) / 255.0).min(a), (f32::from(c[1]) / 255.0).min(a), (f32::from(c[2]) / 255.0).min(a), a]);
        }
        Some(Self { rect, pixels })
    }

    /// Create from straight RGBA8 bytes (`4 * width * height`) covering `rect`.
    pub fn from_straight_rgba8(rect: Rect, straight_rgba8: &[u8]) -> Option<Self> {
        if rect.is_empty() {
            return None;
        }
        let expected = (rect.width() as usize).checked_mul(rect.height() as usize)?;
        let expected_bytes = expected.checked_mul(4)?;
        if straight_rgba8.len() != expected_bytes {
            return None;
        }
        let mut pixels = Vec::with_capacity(expected);
        for c in straight_rgba8.as_chunks::<4>().0 {
            let straight = [f32::from(c[0]) / 255.0, f32::from(c[1]) / 255.0, f32::from(c[2]) / 255.0, f32::from(c[3]) / 255.0];
            pixels.push(premultiply_rgba(straight));
        }
        Some(Self { rect, pixels })
    }

    #[inline]
    pub fn rect(&self) -> Rect {
        self.rect
    }

    #[inline]
    pub fn width(&self) -> usize {
        self.rect.width() as usize
    }

    #[inline]
    pub fn height(&self) -> usize {
        self.rect.height() as usize
    }

    #[inline]
    pub fn pixels(&self) -> &[[f32; 4]] {
        &self.pixels
    }

    #[inline]
    pub fn pixels_mut(&mut self) -> &mut [[f32; 4]] {
        &mut self.pixels
    }

    /// Index of `(x, y)` inside `self.rect`, or `None` if outside.
    #[inline]
    pub fn index(&self, x: i32, y: i32) -> Option<usize> {
        if !self.rect.contains(x, y) {
            return None;
        }
        let dx = (x - self.rect.x0) as usize;
        let dy = (y - self.rect.y0) as usize;
        Some(dy * self.width() + dx)
    }

    /// Premultiplied RGBA pixel at `(x, y)` (returns `[0; 4]` outside bounds).
    #[inline]
    pub fn pixel(&self, x: i32, y: i32) -> [f32; 4] {
        self.index(x, y).and_then(|i| self.pixels.get(i).copied()).unwrap_or([0.0; 4])
    }

    /// Unpremultiplied straight RGBA pixel at `(x, y)` (returns `[0; 4]` outside bounds).
    #[inline]
    pub fn pixel_straight(&self, x: i32, y: i32) -> [f32; 4] {
        unpremultiply_rgba(self.pixel(x, y))
    }

    /// Encode the entire canvas to premultiplied RGBA8 bytes.
    pub fn to_premul_rgba8(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len().saturating_mul(4));
        for &p in &self.pixels {
            out.extend_from_slice(&quantize_premul_rgba8(p));
        }
        out
    }

    /// Encode the entire canvas to straight RGBA8 bytes.
    pub fn to_straight_rgba8(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len().saturating_mul(4));
        for &p in &self.pixels {
            let s = unpremultiply_rgba(p);
            out.extend_from_slice(&[quantize_u8(s[0]), quantize_u8(s[1]), quantize_u8(s[2]), quantize_u8(s[3])]);
        }
        out
    }

    /// Encode only `rect` (clipped to `self.rect`) into `out` as premultiplied RGBA8 without
    /// scanning the rest of the canvas. Returns the clipped rectangle encoded.
    pub fn copy_rect_to_premul_rgba8(&self, rect: Rect, out: &mut Vec<u8>) -> Rect {
        let r = rect.intersect(&self.rect);
        out.clear();
        if r.is_empty() {
            return Rect::EMPTY;
        }
        let w = self.width();
        let rw = r.width() as usize;
        let rh = r.height() as usize;
        out.reserve(rw.saturating_mul(rh).saturating_mul(4));
        for y in r.y0..r.y1 {
            let row = (y - self.rect.y0) as usize * w + (r.x0 - self.rect.x0) as usize;
            if let Some(slice) = self.pixels.get(row..row + rw) {
                for &p in slice {
                    out.extend_from_slice(&quantize_premul_rgba8(p));
                }
            }
        }
        r
    }
}

/// Carried 2D premultiplied paint patch for [`SmudgeMode::Smearing`].
#[derive(Clone, Debug)]
struct CarryPatch {
    side: usize,
    data: Vec<[f32; 4]>,
}

impl CarryPatch {
    #[inline]
    fn sample_bilinear(&self, u: f32, v: f32) -> [f32; 4] {
        let s = self.side;
        if s == 0 || self.data.len() < s * s {
            return [0.0; 4];
        }
        let max = (s - 1) as f32;
        let fx = ((u + 1.0) * 0.5 * max).clamp(0.0, max);
        let fy = ((v + 1.0) * 0.5 * max).clamp(0.0, max);
        let x0 = fx.floor() as usize;
        let y0 = fy.floor() as usize;
        let x1 = (x0 + 1).min(s - 1);
        let y1 = (y0 + 1).min(s - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let p00 = self.data.get(y0 * s + x0).copied().unwrap_or([0.0; 4]);
        let p10 = self.data.get(y0 * s + x1).copied().unwrap_or([0.0; 4]);
        let p01 = self.data.get(y1 * s + x0).copied().unwrap_or([0.0; 4]);
        let p11 = self.data.get(y1 * s + x1).copied().unwrap_or([0.0; 4]);
        lerp4(lerp4(p00, p10, tx), lerp4(p01, p11, tx), ty)
    }
}

/// Incremental live streaming Color Smudge / Blender session.
///
/// Feed points chunk-by-chunk with [`Self::push_points`] and conclude with [`Self::finish`].
/// Every dab updates only its local bounding rectangle, tracks exact coverage (`touched_mask`)
/// and accumulated weighted paint (`patch_accum`), and supports tightly cropped
/// `PatchKind::Blend` extraction via [`Self::extract_blend_patch`].
#[derive(Clone, Debug)]
pub struct SmudgeSession {
    target_layer: SmudgeCanvas,
    sample_source: Option<SmudgeCanvas>,
    /// Separate working buffer when `stroke_opacity < 1.0`.
    /// When `stroke_opacity == 1.0`, `target_layer.pixels` is updated directly with zero extra memory.
    work: Option<Vec<[f32; 4]>>,
    /// Initial snapshot of `target_layer` retained when `stroke_opacity < 1.0` or `sample_source.is_some()`.
    orig: Option<Vec<[f32; 4]>>,
    touched_mask: Vec<f32>,
    patch_accum: Vec<[f32; 4]>,
    dirty_bounds: Rect,
    ctx: BrushContext,
    generator: DabGenerator,
    settings: SmudgeSettings,
    fg_premul: [f32; 4],
    stroke_opacity: f32,
    lock_alpha: bool,
    carry_color: Option<[f32; 4]>,
    carry_patch: Option<CarryPatch>,
    // Reusable per-dab scratch buffers to avoid per-dab heap churn during 60 fps streaming.
    dab_buf: Vec<Dab>,
    dual_buf: Vec<Dab>,
    mask_buf: Vec<f32>,
    blur_src: Vec<[f32; 4]>,
    blur_tmp: Vec<[f32; 4]>,
    blur_dst: Vec<[f32; 4]>,
    prefix_buf: Vec<[f64; 4]>,
    fresh_patch: Vec<[f32; 4]>,
}

impl SmudgeSession {
    /// Start an incremental smudge session on `canvas` at zoom `1.0`.
    pub fn new(canvas: SmudgeCanvas, brush: &BrushSettings, settings: SmudgeSettings, fg_color: [f32; 4]) -> Self {
        Self::with_zoom(canvas, brush, settings, fg_color, 1.0)
    }

    /// Start an incremental smudge session on `canvas` with an explicit view zoom (for zoom-aware
    /// stroke smoothing).
    pub fn with_zoom(canvas: SmudgeCanvas, brush: &BrushSettings, settings: SmudgeSettings, fg_color: [f32; 4], zoom: f32) -> Self {
        Self::with_sample_source(canvas, None, brush, settings, fg_color, zoom)
    }

    /// Start an incremental smudge session writing strictly into `target_layer`, while optionally
    /// reading carry/blur pickups from an immutable `sample_source` backdrop (`sample_all_layers`).
    pub fn with_sample_source(
        target_layer: SmudgeCanvas,
        sample_source: Option<SmudgeCanvas>,
        brush: &BrushSettings,
        settings: SmudgeSettings,
        fg_color: [f32; 4],
        zoom: f32,
    ) -> Self {
        let len = target_layer.pixels.len();
        let ctx = BrushContext::new(brush);
        let generator = DabGenerator::new(&ctx.brush, zoom);
        let settings = settings.sanitized();
        let stroke_opacity = if ctx.brush.opacity.is_finite() { ctx.brush.opacity.clamp(0.0, 1.0) } else { 1.0 };
        let work = if stroke_opacity < 1.0 - 1e-6 { Some(target_layer.pixels.clone()) } else { None };
        let orig = if work.is_some() || sample_source.is_some() { Some(target_layer.pixels.clone()) } else { None };
        Self {
            target_layer,
            sample_source,
            work,
            orig,
            touched_mask: vec![0.0; len],
            patch_accum: vec![[0.0; 4]; len],
            dirty_bounds: Rect::EMPTY,
            ctx,
            generator,
            settings,
            fg_premul: premultiply_rgba(fg_color),
            stroke_opacity,
            lock_alpha: false,
            carry_color: None,
            carry_patch: None,
            dab_buf: Vec::new(),
            dual_buf: Vec::new(),
            mask_buf: Vec::new(),
            blur_src: Vec::new(),
            blur_tmp: Vec::new(),
            blur_dst: Vec::new(),
            prefix_buf: Vec::new(),
            fresh_patch: Vec::new(),
        }
    }

    /// Enable or disable transparent-pixel alpha locking for this smudge session.
    /// When `true`, pixels with `dst[3] <= 1e-6` are skipped and non-empty pixels keep
    /// their existing alpha unchanged while blending straight colour.
    pub fn with_lock_alpha(mut self, lock_alpha: bool) -> Self {
        self.lock_alpha = lock_alpha;
        self
    }

    /// Update the transparent-pixel alpha lock flag on this smudge session.
    pub fn set_lock_alpha(&mut self, lock_alpha: bool) {
        self.lock_alpha = lock_alpha;
    }

    #[inline]
    pub fn lock_alpha(&self) -> bool {
        self.lock_alpha
    }

    /// Feed a batch of stroke points incrementally. Returns `Some(dirty_rect)` when pixels inside
    /// the canvas changed.
    pub fn push_points(&mut self, points: &[StrokePoint]) -> Option<Rect> {
        self.dab_buf.clear();
        self.dual_buf.clear();
        self.generator.push(points, &mut self.dab_buf, &mut self.dual_buf);
        self.process_pending_dabs()
    }

    /// Finalize the stroke (flushing smoothing catch-up / single-click dabs). Returns
    /// `Some(dirty_rect)` when pixels inside the canvas changed.
    pub fn finish(&mut self) -> Option<Rect> {
        self.dab_buf.clear();
        self.dual_buf.clear();
        self.generator.finish(&mut self.dab_buf, &mut self.dual_buf);
        self.process_pending_dabs()
    }

    #[inline]
    pub fn canvas(&self) -> &SmudgeCanvas {
        &self.target_layer
    }

    #[inline]
    pub fn target_layer(&self) -> &SmudgeCanvas {
        &self.target_layer
    }

    #[inline]
    pub fn sample_source(&self) -> Option<&SmudgeCanvas> {
        self.sample_source.as_ref()
    }

    #[inline]
    pub fn into_canvas(self) -> SmudgeCanvas {
        self.target_layer
    }

    #[inline]
    pub fn into_target_layer(self) -> SmudgeCanvas {
        self.target_layer
    }

    /// Per-pixel coverage/touch mask (`0.0..=1.0`, row-major over `canvas.rect()`).
    #[inline]
    pub fn touched_mask(&self) -> &[f32] {
        &self.touched_mask
    }

    /// Per-pixel accumulated patch premultiplied RGBA (row-major over `canvas.rect()`).
    #[inline]
    pub fn patch_accum(&self) -> &[[f32; 4]] {
        &self.patch_accum
    }

    /// Union of all canvas rectangles touched by dabs so far (`Rect::EMPTY` if none).
    #[inline]
    pub fn dirty_bounds(&self) -> Rect {
        self.dirty_bounds
    }

    #[inline]
    pub fn settings(&self) -> SmudgeSettings {
        self.settings
    }

    /// Extract a tightly cropped `(rect, premul_rgba8, mask_u8)` payload suitable for
    /// `PatchKind::Blend`.
    ///
    /// Border rows and columns where `mask_u8 == 0` are cropped out. Applying
    /// `out = dst * (1 - m) + patch_premul * m` onto the original unblended canvas reproduces
    /// [`Self::canvas`] within 8-bit quantization accuracy across opaque, translucent, and
    /// transparent regions (including alpha attenuation and ink spread into transparency).
    pub fn extract_blend_patch(&self) -> Option<(Rect, Vec<u8>, Vec<u8>)> {
        let dirty = self.dirty_bounds.intersect(&self.target_layer.rect);
        if dirty.is_empty() || self.stroke_opacity <= 0.0 {
            return None;
        }
        let cw = self.target_layer.width();
        let (cx0, cy0) = (self.target_layer.rect.x0, self.target_layer.rect.y0);
        let op = self.stroke_opacity;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for y in dirty.y0..dirty.y1 {
            let row = (y - cy0) as usize * cw;
            for x in dirty.x0..dirty.x1 {
                let i = row + (x - cx0) as usize;
                let m = self.touched_mask.get(i).copied().unwrap_or(0.0) * op;
                if quantize_u8(m) > 0 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        if min_x > max_x || min_y > max_y {
            return None;
        }
        let crop = Rect::new(min_x, min_y, max_x.saturating_add(1), max_y.saturating_add(1));
        let pw = crop.width() as usize;
        let ph = crop.height() as usize;
        let count = pw.checked_mul(ph)?;
        let mut rgba8 = Vec::with_capacity(count.checked_mul(4)?);
        let mut mask8 = Vec::with_capacity(count);
        for y in crop.y0..crop.y1 {
            let row = (y - cy0) as usize * cw;
            for x in crop.x0..crop.x1 {
                let i = row + (x - cx0) as usize;
                let raw_m = self.touched_mask.get(i).copied().unwrap_or(0.0);
                let m_u8 = quantize_u8(raw_m * op);
                mask8.push(m_u8);
                if m_u8 == 0 || raw_m <= 1e-6 {
                    rgba8.extend_from_slice(&[0, 0, 0, 0]);
                } else {
                    let acc = self.patch_accum.get(i).copied().unwrap_or([0.0; 4]);
                    let inv = 1.0 / raw_m;
                    let q = [acc[0] * inv, acc[1] * inv, acc[2] * inv, acc[3] * inv];
                    rgba8.extend_from_slice(&quantize_premul_rgba8(q));
                }
            }
        }
        Some((crop, rgba8, mask8))
    }

    fn process_pending_dabs(&mut self) -> Option<Rect> {
        let dabs = std::mem::take(&mut self.dab_buf);
        let mut step_dirty = Rect::EMPTY;
        for dab in &dabs {
            if let Some(r) = self.apply_dab(dab) {
                step_dirty = step_dirty.union(&r);
                self.dirty_bounds = self.dirty_bounds.union(&r);
            }
        }
        let mut recycled = dabs;
        recycled.clear();
        self.dab_buf = recycled;
        (!step_dirty.is_empty()).then_some(step_dirty)
    }

    fn apply_dab(&mut self, dab: &Dab) -> Option<Rect> {
        if !(dab.center.x.is_finite()
            && dab.center.y.is_finite()
            && dab.radius.is_finite()
            && dab.alpha.is_finite()
            && dab.opacity.is_finite()
            && dab.angle.is_finite()
            && dab.roundness.is_finite())
        {
            return None;
        }
        if dab.radius <= 0.0 || dab.alpha <= 0.0 || dab.opacity <= 0.0 {
            return None;
        }
        let full_rect = self.ctx.dab_rect(dab, false);
        let rect = full_rect.intersect(&self.target_layer.rect);
        if rect.is_empty() {
            return None;
        }
        // Rasterize full brush tip (round/elliptical/sampled/direction/hardness/noise/each_tip texture/flow).
        self.ctx.rasterize(dab, false, rect, &mut self.mask_buf);
        // Apply stroke-level Texture mask when `texture.enabled && !texture.each_tip` so paper/canvas
        // textures modulate sequential smudge dabs cleanly.
        if self.ctx.brush.texture.enabled && !self.ctx.brush.texture.each_tip {
            let mode = self.ctx.brush.texture.mode;
            let depth = self.ctx.brush.texture.depth.clamp(0.0, 1.0);
            let rw = rect.width() as usize;
            for yy in 0..rect.height() as usize {
                let y = rect.y0 + yy as i32;
                let base = yy * rw;
                for xx in 0..rw {
                    if let Some(slot) = self.mask_buf.get_mut(base + xx)
                        && *slot > 0.0
                    {
                        let x = rect.x0 + xx as i32;
                        *slot = texture_combine(mode, *slot, self.ctx.texture_at(x, y), depth);
                    }
                }
            }
        }
        match self.settings.mode {
            SmudgeMode::Dulling => self.apply_dulling_dab(dab, rect),
            SmudgeMode::Smearing => self.apply_smearing_dab(dab, rect),
            SmudgeMode::Blur => self.apply_blur_dab(dab, rect),
        }
    }

    #[inline]
    fn work_pixels(&self) -> &[[f32; 4]] {
        self.work.as_deref().unwrap_or(&self.target_layer.pixels)
    }

    /// Sample a clamped premultiplied pickup pixel at `(x, y)`, compositing the active
    /// `target_layer` working buffer over the immutable `sample_source` when `sample_source` is
    /// present.
    #[inline]
    fn pickup_pixel_clamped(&self, x: i32, y: i32) -> [f32; 4] {
        let cr = self.target_layer.rect;
        let cx = x.clamp(cr.x0, cr.x1 - 1);
        let cy = y.clamp(cr.y0, cr.y1 - 1);
        let idx = (cy - cr.y0) as usize * self.target_layer.width() + (cx - cr.x0) as usize;
        let work_px = self.work_pixels().get(idx).copied().unwrap_or([0.0; 4]);
        let Some(src) = self.sample_source.as_ref() else {
            return work_px;
        };
        let src_px = if src.rect == cr { src.pixels.get(idx).copied().unwrap_or([0.0; 4]) } else { src.pixel(cx, cy) };
        let m = self.touched_mask.get(idx).copied().unwrap_or(0.0);
        if m <= 1e-6 {
            return src_px;
        }
        let orig_a = self.orig.as_ref().and_then(|o| o.get(idx)).map_or(0.0, |p| p[3]);
        if orig_a <= 1e-6 {
            let inv_a = (1.0 - work_px[3]).clamp(0.0, 1.0);
            [work_px[0] + src_px[0] * inv_a, work_px[1] + src_px[1] * inv_a, work_px[2] + src_px[2] * inv_a, (work_px[3] + src_px[3] * inv_a).clamp(0.0, 1.0)]
        } else {
            lerp4(src_px, work_px, m)
        }
    }

    /// Bilinearly sample the pickup buffer at continuous document coordinates `(wx, wy)` where
    /// integer `(x, y)` sits at pixel centre `(x + 0.5, y + 0.5)`.
    #[inline]
    fn sample_pickup_bilinear(&self, wx: f32, wy: f32) -> [f32; 4] {
        let cr = self.target_layer.rect;
        let fx = wx.clamp(cr.x0 as f32, (cr.x1 - 1) as f32);
        let fy = wy.clamp(cr.y0 as f32, (cr.y1 - 1) as f32);
        let x0 = fx.floor() as i32;
        let y0 = fy.floor() as i32;
        let x1 = (x0 + 1).min(cr.x1 - 1);
        let y1 = (y0 + 1).min(cr.y1 - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let p00 = self.pickup_pixel_clamped(x0, y0);
        let p10 = self.pickup_pixel_clamped(x1, y0);
        let p01 = self.pickup_pixel_clamped(x0, y1);
        let p11 = self.pickup_pixel_clamped(x1, y1);
        lerp4(lerp4(p00, p10, tx), lerp4(p01, p11, tx), ty)
    }

    /// Apply one premultiplied pixel blend `work = lerp(work, src, k)` while maintaining the exact
    /// replace-lerp invariants (`touched_mask`, `patch_accum`, and live `target_layer`).
    /// When `self.lock_alpha` is `true`, skips `dst[3] <= 1e-6` and preserves existing alpha.
    /// Returns `true` when the pixel was modified.
    #[inline]
    fn blend_pixel_at(&mut self, idx: usize, src: [f32; 4], k: f32) -> bool {
        let (src, k) = if self.lock_alpha {
            let dst_a = self.work_pixels().get(idx).map_or(0.0, |p| p[3]).clamp(0.0, 1.0);
            if dst_a <= 1e-6 {
                return false;
            }
            let src_a = src[3].clamp(0.0, 1.0);
            if src_a <= 1e-6 {
                return false;
            }
            let eff_k = (k.clamp(0.0, 1.0) * src_a).clamp(0.0, 1.0);
            if eff_k <= 0.0 {
                return false;
            }
            let inv_sa = 1.0 / src_a;
            let locked_src =
                [(src[0] * inv_sa).clamp(0.0, 1.0) * dst_a, (src[1] * inv_sa).clamp(0.0, 1.0) * dst_a, (src[2] * inv_sa).clamp(0.0, 1.0) * dst_a, dst_a];
            (locked_src, eff_k)
        } else {
            let k = k.clamp(0.0, 1.0);
            if k <= 0.0 {
                return false;
            }
            (src, k)
        };
        let inv = 1.0 - k;
        if let Some(m) = self.touched_mask.get_mut(idx) {
            *m = (*m + k * (1.0 - *m)).min(1.0);
        }
        if let Some(acc) = self.patch_accum.get_mut(idx) {
            acc[0] = acc[0] * inv + src[0] * k;
            acc[1] = acc[1] * inv + src[1] * k;
            acc[2] = acc[2] * inv + src[2] * k;
            acc[3] = acc[3] * inv + src[3] * k;
        }
        if let (Some(work), Some(orig)) = (self.work.as_mut(), self.orig.as_ref()) {
            if let Some(w) = work.get_mut(idx) {
                let mut next = lerp4(*w, src, k);
                if self.lock_alpha {
                    next[3] = w[3];
                }
                *w = next;
            }
            if let (Some(out), Some(&o), Some(&m), Some(&acc)) =
                (self.target_layer.pixels.get_mut(idx), orig.get(idx), self.touched_mask.get(idx), self.patch_accum.get(idx))
            {
                let op = self.stroke_opacity;
                let om = (op * m).clamp(0.0, 1.0);
                let s = 1.0 - om;
                out[0] = o[0] * s + acc[0] * op;
                out[1] = o[1] * s + acc[1] * op;
                out[2] = o[2] * s + acc[2] * op;
                out[3] = if self.lock_alpha { o[3] } else { o[3] * s + acc[3] * op };
            }
        } else if let Some(p) = self.target_layer.pixels.get_mut(idx) {
            let mut next = lerp4(*p, src, k);
            if self.lock_alpha {
                next[3] = p[3];
            }
            *p = next;
        }
        true
    }

    fn apply_dulling_dab(&mut self, dab: &Dab, rect: Rect) -> Option<Rect> {
        let len = self.settings.smudge_length;
        let sr = self.settings.smudge_radius;
        let cr = self.settings.color_rate;
        let carry_rate = per_dab_rate(len, self.ctx.brush.spacing, 0.05);
        let deposit_rate = per_dab_rate(cr, self.ctx.brush.spacing, 0.05);
        if carry_rate <= 0.0 && deposit_rate <= 0.0 {
            return None;
        }

        let dab_op_base = dab.opacity.clamp(0.0, 1.0);
        if dab_op_base <= 0.0 {
            return None;
        }

        let rw = rect.width() as usize;
        let cw = self.target_layer.width();
        let (cx0, cy0) = (self.target_layer.rect.x0, self.target_layer.rect.y0);

        // Pure foreground deposit when `smudge_length == 0.0` (no pickup smear).
        if carry_rate <= 0.0 {
            let mut changed = false;
            for yy in 0..rect.height() as usize {
                let y = rect.y0 + yy as i32;
                let row = (y - cy0) as usize * cw;
                let mrow = yy * rw;
                for xx in 0..rw {
                    let m = self.mask_buf.get(mrow + xx).copied().unwrap_or(0.0);
                    let dep_k = (m * dab_op_base * deposit_rate).clamp(0.0, 1.0);
                    if dep_k <= 0.0 {
                        continue;
                    }
                    let x = rect.x0 + xx as i32;
                    changed |= self.blend_pixel_at(row + (x - cx0) as usize, self.fg_premul, dep_k);
                }
            }
            return changed.then_some(rect);
        }

        let reach = self.dab_smear_reach(dab);
        let (cx, cy) = (dab.center.x as f32, dab.center.y as f32);
        let (sn, cs) = dab.angle.sin_cos();
        let side = match &self.carry_patch {
            Some(p) => p.side,
            None => {
                let nominal_reach = (self.ctx.brush.size * 0.5 * std::f32::consts::SQRT_2).max(reach);
                ((nominal_reach * 2.0).ceil() as usize).saturating_add(1).clamp(17, MAX_SMEAR_SIDE)
            }
        };

        // Sample spatially varying local pickup in tip-local coordinates and soft-blur it
        // proportional to `smudge_radius` so multi-color edges soften naturally without flattening
        // the entire dab into one uniform mud color.
        self.sample_tip_patch(cx, cy, reach, cs, sn, side);
        let patch_radius = (side.saturating_sub(1)) as f32 * 0.5;
        let patch_sigma = (patch_radius * sr.max(0.05) * 0.45).clamp(0.5, 24.0);
        let fresh = std::mem::take(&mut self.fresh_patch);
        self.blur_src.clear();
        self.blur_src.extend_from_slice(&fresh);
        self.blur_rgba_buffer(side, side, patch_sigma);
        self.fresh_patch = fresh;
        self.fresh_patch.clear();
        self.fresh_patch.extend_from_slice(&self.blur_dst);

        let is_first = self.carry_patch.is_none();
        if is_first {
            self.carry_patch = Some(CarryPatch { side, data: self.fresh_patch.clone() });
        }

        let mut changed = false;
        if let Some(carry) = self.carry_patch.take() {
            let inv_reach = 1.0 / reach.max(1.0);
            for yy in 0..rect.height() as usize {
                let y = rect.y0 + yy as i32;
                let dy = y as f32 + 0.5 - cy;
                let row = (y - cy0) as usize * cw;
                let mrow = yy * rw;
                for xx in 0..rw {
                    let m = self.mask_buf.get(mrow + xx).copied().unwrap_or(0.0);
                    let carry_k = (m * dab_op_base * carry_rate).clamp(0.0, 1.0);
                    let dep_k = (m * dab_op_base * deposit_rate).clamp(0.0, 1.0);
                    let k_total = 1.0 - (1.0 - carry_k) * (1.0 - dep_k);
                    if k_total <= 0.0 {
                        continue;
                    }
                    let x = rect.x0 + xx as i32;
                    let dx = x as f32 + 0.5 - cx;
                    let tx = dx * cs - dy * sn;
                    let ty = -dx * sn - dy * cs;
                    let carried_p = carry.sample_bilinear(tx * inv_reach, ty * inv_reach);
                    let src_p = if dep_k <= 0.0 { carried_p } else { lerp4(carried_p, self.fg_premul, dep_k / k_total) };
                    changed |= self.blend_pixel_at(row + (x - cx0) as usize, src_p, k_total);
                }
            }
            self.carry_patch = Some(carry);
        }

        if !is_first && let Some(carry) = self.carry_patch.as_mut() {
            let keep = dab_persistence(len, self.ctx.brush.spacing);
            for (c, &f) in carry.data.iter_mut().zip(&self.fresh_patch) {
                *c = lerp4(f, *c, keep);
            }
        }

        changed.then_some(rect)
    }

    fn apply_smearing_dab(&mut self, dab: &Dab, rect: Rect) -> Option<Rect> {
        let len = self.settings.smudge_length;
        let sr = self.settings.smudge_radius;
        let cr = self.settings.color_rate;
        let reach = self.dab_smear_reach(dab);
        let (cx, cy) = (dab.center.x as f32, dab.center.y as f32);
        let (sn, cs) = dab.angle.sin_cos();

        // Choose a stable carried-patch grid side on dab 0 (1:1 canvas resolution up to MAX_SMEAR_SIDE).
        let side = match &self.carry_patch {
            Some(p) => p.side,
            None => {
                let nominal_reach = (self.ctx.brush.size * 0.5 * std::f32::consts::SQRT_2).max(reach);
                ((nominal_reach * 2.0).ceil() as usize).saturating_add(1).clamp(17, MAX_SMEAR_SIDE)
            }
        };

        // 1. Sample fresh canvas patch in tip-local coordinates BEFORE stamping so persistence
        //    follows a clean exponential decay without self-reinforcing aliasing.
        self.sample_tip_patch(cx, cy, reach, cs, sn, side);
        if sr > 0.01 {
            // Soften fresh pickup proportional to `smudge_radius` in patch texels.
            let patch_radius = (side.saturating_sub(1)) as f32 * 0.5;
            let patch_sigma = (patch_radius * sr * 0.35).min(16.0);
            if patch_sigma >= 0.35 {
                let fresh = std::mem::take(&mut self.fresh_patch);
                self.blur_src.clear();
                self.blur_src.extend_from_slice(&fresh);
                self.blur_rgba_buffer(side, side, patch_sigma);
                self.fresh_patch = fresh;
                self.fresh_patch.clear();
                self.fresh_patch.extend_from_slice(&self.blur_dst);
            }
        }

        // 2. First dab initializes the carried patch; subsequent dabs stamp the carried patch first.
        let is_first = self.carry_patch.is_none();
        if is_first {
            self.carry_patch = Some(CarryPatch { side, data: self.fresh_patch.clone() });
        }

        let mut changed = false;
        let should_stamp = !is_first || cr > 0.0 || sr > 0.01;
        if should_stamp {
            let carry_base = if len > 0.0 {
                0.95 * len
            } else if cr <= 0.0 && sr > 0.01 {
                0.5 * sr
            } else {
                0.0
            };
            let carry_rate = per_dab_rate(carry_base, self.ctx.brush.spacing, 0.40);
            let deposit_rate = per_dab_rate(cr, self.ctx.brush.spacing, 0.05);
            let dab_op_base = dab.opacity.clamp(0.0, 1.0);
            if dab_op_base > 0.0
                && (carry_rate > 0.0 || deposit_rate > 0.0)
                && let Some(carry) = self.carry_patch.take()
            {
                let inv_reach = 1.0 / reach.max(1.0);
                let rw = rect.width() as usize;
                let cw = self.target_layer.width();
                let (cx0, cy0) = (self.target_layer.rect.x0, self.target_layer.rect.y0);
                for yy in 0..rect.height() as usize {
                    let y = rect.y0 + yy as i32;
                    let dy = y as f32 + 0.5 - cy;
                    let row = (y - cy0) as usize * cw;
                    let mrow = yy * rw;
                    for xx in 0..rw {
                        let m = self.mask_buf.get(mrow + xx).copied().unwrap_or(0.0);
                        let carry_k = (m * dab_op_base * carry_rate).clamp(0.0, 1.0);
                        let dep_k = (m * dab_op_base * deposit_rate).clamp(0.0, 1.0);
                        let k_total = 1.0 - (1.0 - carry_k) * (1.0 - dep_k);
                        if k_total <= 0.0 {
                            continue;
                        }
                        let x = rect.x0 + xx as i32;
                        let dx = x as f32 + 0.5 - cx;
                        // Canvas offset (y-down) -> tip-local (y-up), rotated by -angle.
                        let tx = dx * cs - dy * sn;
                        let ty = -dx * sn - dy * cs;
                        let carried_p = carry.sample_bilinear(tx * inv_reach, ty * inv_reach);
                        let src_p = if dep_k <= 0.0 {
                            carried_p
                        } else if carry_k <= 0.0 {
                            self.fg_premul
                        } else {
                            lerp4(carried_p, self.fg_premul, dep_k / k_total)
                        };
                        changed |= self.blend_pixel_at(row + (x - cx0) as usize, src_p, k_total);
                    }
                }
                self.carry_patch = Some(carry);
            }
        }

        // 3. Update carried 2D patch towards the freshly sampled canvas weighted by `smudge_length`.
        if !is_first && let Some(carry) = self.carry_patch.as_mut() {
            let keep = dab_persistence(len, self.ctx.brush.spacing);
            for (c, &f) in carry.data.iter_mut().zip(&self.fresh_patch) {
                *c = lerp4(f, *c, keep);
            }
        }

        changed.then_some(rect)
    }

    fn apply_blur_dab(&mut self, dab: &Dab, rect: Rect) -> Option<Rect> {
        let len = self.settings.smudge_length;
        let sr = self.settings.smudge_radius;
        let cr = self.settings.color_rate;
        let blur_amt = self.settings.effective_blur_strength();
        let blur_rate = per_dab_rate(blur_amt, self.ctx.brush.spacing, 0.05);
        let carry_rate = per_dab_rate(len, self.ctx.brush.spacing, 0.05);
        let deposit_rate = per_dab_rate(cr, self.ctx.brush.spacing, 0.05);
        let dull_mix = (len * 0.22).clamp(0.0, 0.30);
        let base_rate = blur_rate.max(if dull_mix > 0.0 { carry_rate } else { 0.0 });
        if base_rate <= 0.0 && deposit_rate <= 0.0 {
            return None;
        }
        let dab_op_base = dab.opacity.clamp(0.0, 1.0);
        if dab_op_base <= 0.0 {
            return None;
        }

        let rw = rect.width() as usize;
        let cw = self.target_layer.width();
        let (cx0, cy0) = (self.target_layer.rect.x0, self.target_layer.rect.y0);

        if base_rate <= 0.0 {
            let mut changed = false;
            for yy in 0..rect.height() as usize {
                let y = rect.y0 + yy as i32;
                let row = (y - cy0) as usize * cw;
                let mrow = yy * rw;
                for xx in 0..rw {
                    let m = self.mask_buf.get(mrow + xx).copied().unwrap_or(0.0);
                    let dep_k = (m * dab_op_base * deposit_rate).clamp(0.0, 1.0);
                    if dep_k <= 0.0 {
                        continue;
                    }
                    let x = rect.x0 + xx as i32;
                    changed |= self.blend_pixel_at(row + (x - cx0) as usize, self.fg_premul, dep_k);
                }
            }
            return changed.then_some(rect);
        }

        let sigma = blur_sigma(dab.radius, sr);
        let halo = (sigma * 2.5).ceil().clamp(2.0, 192.0) as i32;
        let win = rect.inflate(halo).intersect(&self.target_layer.rect);
        if win.is_empty() {
            return None;
        }
        let ww = win.width() as usize;
        let wh = win.height() as usize;

        // Copy only the local blur window (no full-canvas scan).
        self.blur_src.clear();
        self.blur_src.reserve(ww.saturating_mul(wh));
        if self.sample_source.is_none() {
            let work = self.work.as_deref().unwrap_or(&self.target_layer.pixels);
            for y in win.y0..win.y1 {
                let start = (y - cy0) as usize * cw + (win.x0 - cx0) as usize;
                if let Some(slice) = work.get(start..start + ww) {
                    self.blur_src.extend_from_slice(slice);
                }
            }
        } else {
            for y in win.y0..win.y1 {
                for x in win.x0..win.x1 {
                    self.blur_src.push(self.pickup_pixel_clamped(x, y));
                }
            }
        }
        if self.blur_src.len() != ww * wh {
            return None;
        }

        if blur_rate > 0.0 {
            self.blur_rgba_buffer(ww, wh, sigma);
        } else {
            self.blur_dst.clear();
            self.blur_dst.extend_from_slice(&self.blur_src);
        }

        // Gentle dulling pickup from the blurred dab centre when `smudge_length > 0`.
        let center_x = (dab.center.x.floor() as i32).clamp(win.x0, win.x1 - 1);
        let center_y = (dab.center.y.floor() as i32).clamp(win.y0, win.y1 - 1);
        let center_idx = (center_y - win.y0) as usize * ww + (center_x - win.x0) as usize;
        let center_blurred = self.blur_dst.get(center_idx).copied().unwrap_or([0.0; 4]);
        let keep = dab_persistence(len, self.ctx.brush.spacing);
        let carry = match self.carry_color {
            None => center_blurred,
            Some(prev) => lerp4(center_blurred, prev, keep),
        };
        self.carry_color = Some(carry);

        let mut changed = false;
        for yy in 0..rect.height() as usize {
            let y = rect.y0 + yy as i32;
            let row = (y - cy0) as usize * cw;
            let brow = (y - win.y0) as usize * ww + (rect.x0 - win.x0) as usize;
            let mrow = yy * rw;
            for xx in 0..rw {
                let m = self.mask_buf.get(mrow + xx).copied().unwrap_or(0.0);
                let base_k = (m * dab_op_base * base_rate).clamp(0.0, 1.0);
                let dep_k = (m * dab_op_base * deposit_rate).clamp(0.0, 1.0);
                let k_total = 1.0 - (1.0 - base_k) * (1.0 - dep_k);
                if k_total <= 0.0 {
                    continue;
                }
                let blurred_p = self.blur_dst.get(brow + xx).copied().unwrap_or([0.0; 4]);
                let combined_p = if dull_mix > 0.0 { lerp4(blurred_p, carry, dull_mix) } else { blurred_p };
                let src_p = if dep_k <= 0.0 {
                    combined_p
                } else if base_k <= 0.0 {
                    self.fg_premul
                } else {
                    lerp4(combined_p, self.fg_premul, dep_k / k_total)
                };
                let x = rect.x0 + xx as i32;
                changed |= self.blend_pixel_at(row + (x - cx0) as usize, src_p, k_total);
            }
        }
        changed.then_some(rect)
    }

    #[inline]
    fn dab_smear_reach(&self, dab: &Dab) -> f32 {
        let sampled = self.ctx.brush.tip.bitmap().is_some();
        if sampled { (dab.radius * std::f32::consts::SQRT_2).max(1.0) } else { crate::tip_reach(dab.radius, self.ctx.brush.hardness).max(dab.radius).max(1.0) }
    }

    fn sample_tip_patch(&mut self, cx: f32, cy: f32, reach: f32, cs: f32, sn: f32, side: usize) {
        self.fresh_patch.clear();
        self.fresh_patch.reserve(side.saturating_mul(side));
        let inv_max = 2.0 / (side.saturating_sub(1).max(1)) as f32;
        for iy in 0..side {
            let v = iy as f32 * inv_max - 1.0;
            let ty = v * reach;
            for ix in 0..side {
                let u = ix as f32 * inv_max - 1.0;
                let tx = u * reach;
                // Inverse of forward rotation: canvas offset (y-down) from tip-local (y-up).
                let dx = tx * cs - ty * sn;
                let dy = -(tx * sn + ty * cs);
                let p = self.sample_pickup_bilinear(cx + dx - 0.5, cy + dy - 0.5);
                self.fresh_patch.push(p);
            }
        }
    }

    /// Premultiplied separable Gaussian (exact for `sigma <= 3.0`, 3-pass Kovesi box blur for
    /// `sigma > 3.0` so cost is O(1) per pixel at any radius). Reads `self.blur_src`, writes
    /// `self.blur_dst`.
    fn blur_rgba_buffer(&mut self, w: usize, h: usize, sigma: f32) {
        let len = w.saturating_mul(h);
        if len == 0 || self.blur_src.len() < len {
            self.blur_dst.clear();
            return;
        }
        if sigma <= 0.1 {
            self.blur_dst.clear();
            self.blur_dst.extend_from_slice(&self.blur_src[..len]);
            return;
        }
        self.blur_tmp.resize(len, [0.0; 4]);
        self.blur_dst.resize(len, [0.0; 4]);
        if sigma <= 3.0 {
            let radius = (sigma * 3.0).ceil().clamp(1.0, 10.0) as usize;
            let mut weights = [0.0f32; 21];
            let klen = 2 * radius + 1;
            let inv_2s2 = 1.0 / (2.0 * sigma * sigma);
            let mut sum = 0.0f32;
            for (i, slot) in weights.iter_mut().enumerate().take(klen) {
                let d = i as f32 - radius as f32;
                let wt = (-d * d * inv_2s2).exp();
                *slot = wt;
                sum += wt;
            }
            let inv_sum = 1.0 / sum.max(1e-9);
            for wt in &mut weights[..klen] {
                *wt *= inv_sum;
            }
            // Horizontal pass: blur_src -> blur_tmp.
            for y in 0..h {
                let row = y * w;
                for x in 0..w {
                    let mut acc = [0.0f32; 4];
                    for (ki, &wt) in weights[..klen].iter().enumerate() {
                        let sx = (x as isize + ki as isize - radius as isize).clamp(0, w as isize - 1) as usize;
                        let p = self.blur_src[row + sx];
                        acc[0] += p[0] * wt;
                        acc[1] += p[1] * wt;
                        acc[2] += p[2] * wt;
                        acc[3] += p[3] * wt;
                    }
                    self.blur_tmp[row + x] = acc;
                }
            }
            // Vertical pass: blur_tmp -> blur_dst.
            for x in 0..w {
                for y in 0..h {
                    let mut acc = [0.0f32; 4];
                    for (ki, &wt) in weights[..klen].iter().enumerate() {
                        let sy = (y as isize + ki as isize - radius as isize).clamp(0, h as isize - 1) as usize;
                        let p = self.blur_tmp[sy * w + x];
                        acc[0] += p[0] * wt;
                        acc[1] += p[1] * wt;
                        acc[2] += p[2] * wt;
                        acc[3] += p[3] * wt;
                    }
                    self.blur_dst[y * w + x] = acc;
                }
            }
            return;
        }
        // 3-pass separable box blur approximating a Gaussian in O(1) time per pixel.
        let boxes = boxes_for_gauss(sigma);
        self.blur_dst[..len].copy_from_slice(&self.blur_src[..len]);
        for bw in boxes {
            let r = bw / 2;
            if r == 0 {
                continue;
            }
            box_blur_h(&self.blur_dst[..len], &mut self.blur_tmp[..len], w, h, r, &mut self.prefix_buf);
            box_blur_v(&self.blur_tmp[..len], &mut self.blur_dst[..len], w, h, r, &mut self.prefix_buf);
        }
    }
}

/// Kovesi's 3-pass box-width solver matching a Gaussian of standard deviation `sigma`.
fn boxes_for_gauss(sigma: f32) -> [usize; 3] {
    let n = 3.0f32;
    let w_ideal = ((12.0 * sigma * sigma / n) + 1.0).sqrt();
    let mut wl = w_ideal.floor() as usize;
    if wl.is_multiple_of(2) {
        wl = wl.saturating_sub(1);
    }
    wl = wl.max(1);
    let wu = wl + 2;
    let m_ideal = (12.0 * sigma * sigma - n * (wl * wl) as f32 - 4.0 * n * wl as f32 - 3.0 * n) / (-4.0 * wl as f32 - 4.0);
    let m = m_ideal.round().clamp(0.0, n) as usize;
    [if 0 < m { wl } else { wu }, if 1 < m { wl } else { wu }, if 2 < m { wl } else { wu }]
}

/// 1D horizontal clamped box blur using `f64` prefix sums (zero cumulative drift, O(1) per pixel).
fn box_blur_h(src: &[[f32; 4]], dst: &mut [[f32; 4]], w: usize, h: usize, radius: usize, prefix: &mut Vec<[f64; 4]>) {
    let inv = 1.0 / (2 * radius + 1) as f64;
    prefix.resize(w + 1, [0.0; 4]);
    for y in 0..h {
        let row = y * w;
        prefix[0] = [0.0; 4];
        for x in 0..w {
            let p = src[row + x];
            let prev = prefix[x];
            prefix[x + 1] = [prev[0] + f64::from(p[0]), prev[1] + f64::from(p[1]), prev[2] + f64::from(p[2]), prev[3] + f64::from(p[3])];
        }
        let first = src[row];
        let last = src[row + w - 1];
        for x in 0..w {
            let left_clamp = radius.saturating_sub(x) as f64;
            let right_clamp = (x + radius + 1).saturating_sub(w) as f64;
            let lo = x.saturating_sub(radius);
            let hi = (x + radius + 1).min(w);
            let s_hi = prefix[hi];
            let s_lo = prefix[lo];
            dst[row + x] = [
                ((left_clamp * f64::from(first[0]) + (s_hi[0] - s_lo[0]) + right_clamp * f64::from(last[0])) * inv) as f32,
                ((left_clamp * f64::from(first[1]) + (s_hi[1] - s_lo[1]) + right_clamp * f64::from(last[1])) * inv) as f32,
                ((left_clamp * f64::from(first[2]) + (s_hi[2] - s_lo[2]) + right_clamp * f64::from(last[2])) * inv) as f32,
                ((left_clamp * f64::from(first[3]) + (s_hi[3] - s_lo[3]) + right_clamp * f64::from(last[3])) * inv) as f32,
            ];
        }
    }
}

/// 1D vertical clamped box blur using `f64` prefix sums (zero cumulative drift, O(1) per pixel).
fn box_blur_v(src: &[[f32; 4]], dst: &mut [[f32; 4]], w: usize, h: usize, radius: usize, prefix: &mut Vec<[f64; 4]>) {
    let inv = 1.0 / (2 * radius + 1) as f64;
    prefix.resize(h + 1, [0.0; 4]);
    for x in 0..w {
        prefix[0] = [0.0; 4];
        for y in 0..h {
            let p = src[y * w + x];
            let prev = prefix[y];
            prefix[y + 1] = [prev[0] + f64::from(p[0]), prev[1] + f64::from(p[1]), prev[2] + f64::from(p[2]), prev[3] + f64::from(p[3])];
        }
        let first = src[x];
        let last = src[(h - 1) * w + x];
        for y in 0..h {
            let top_clamp = radius.saturating_sub(y) as f64;
            let bot_clamp = (y + radius + 1).saturating_sub(h) as f64;
            let lo = y.saturating_sub(radius);
            let hi = (y + radius + 1).min(h);
            let s_hi = prefix[hi];
            let s_lo = prefix[lo];
            dst[y * w + x] = [
                ((top_clamp * f64::from(first[0]) + (s_hi[0] - s_lo[0]) + bot_clamp * f64::from(last[0])) * inv) as f32,
                ((top_clamp * f64::from(first[1]) + (s_hi[1] - s_lo[1]) + bot_clamp * f64::from(last[1])) * inv) as f32,
                ((top_clamp * f64::from(first[2]) + (s_hi[2] - s_lo[2]) + bot_clamp * f64::from(last[2])) * inv) as f32,
                ((top_clamp * f64::from(first[3]) + (s_hi[3] - s_lo[3]) + bot_clamp * f64::from(last[3])) * inv) as f32,
            ];
        }
    }
}

/// Apply an extracted `PatchKind::Blend` payload `(patch_rect, patch_premul_rgba8, mask_u8)` onto
/// a premultiplied RGBA8 destination buffer (`dst_rect`) using exact replace-lerp:
/// `out = dst * (1 - m) + patch_premul * m`.
pub fn apply_blend_patch(dst_premul_rgba8: &mut [u8], dst_rect: Rect, patch_rect: Rect, patch_premul_rgba8: &[u8], mask_u8: &[u8]) {
    let clip = dst_rect.intersect(&patch_rect);
    if clip.is_empty() {
        return;
    }
    let dw = dst_rect.width() as usize;
    let pw = patch_rect.width() as usize;
    for y in clip.y0..clip.y1 {
        let drow = (y - dst_rect.y0) as usize * dw;
        let prow = (y - patch_rect.y0) as usize * pw;
        for x in clip.x0..clip.x1 {
            let pi = prow + (x - patch_rect.x0) as usize;
            let Some(&m_byte) = mask_u8.get(pi) else { continue };
            if m_byte == 0 {
                continue;
            }
            let di = (drow + (x - dst_rect.x0) as usize) * 4;
            let p4 = pi * 4;
            let (Some(dpx), Some(ppx)) = (dst_premul_rgba8.get_mut(di..di + 4), patch_premul_rgba8.get(p4..p4 + 4)) else {
                continue;
            };
            if m_byte == 255 {
                dpx.copy_from_slice(ppx);
                continue;
            }
            let m = f32::from(m_byte) / 255.0;
            let inv = 1.0 - m;
            let a = quantize_u8((f32::from(dpx[3]) * inv + f32::from(ppx[3]) * m) / 255.0);
            dpx[0] = quantize_u8((f32::from(dpx[0]) * inv + f32::from(ppx[0]) * m) / 255.0).min(a);
            dpx[1] = quantize_u8((f32::from(dpx[1]) * inv + f32::from(ppx[1]) * m) / 255.0).min(a);
            dpx[2] = quantize_u8((f32::from(dpx[2]) * inv + f32::from(ppx[2]) * m) / 255.0).min(a);
            dpx[3] = a;
        }
    }
}

/// Compute the padded sampling bounds needed to execute a smudge stroke on a document surface.
pub fn smudge_stroke_read_bounds(stroke: &Stroke, settings: &SmudgeSettings) -> (Rect, Rect) {
    let settings = settings.sanitized();
    let ctx = BrushContext::new(&stroke.brush);
    let ds = crate::dabs(stroke);
    if ds.is_empty() {
        return (Rect::EMPTY, Rect::EMPTY);
    }
    let mut bounds = Rect::EMPTY;
    let mut max_radius = 0.0f32;
    for d in &ds {
        if d.center.x.is_finite() && d.center.y.is_finite() && d.radius.is_finite() && d.radius > 0.0 {
            bounds = bounds.union(&ctx.dab_rect(d, false));
            max_radius = max_radius.max(d.radius);
        }
    }
    if bounds.is_empty() {
        return (Rect::EMPTY, Rect::EMPTY);
    }
    let halo = match settings.mode {
        SmudgeMode::Blur => (blur_sigma(max_radius, settings.smudge_radius) * 2.5).ceil().clamp(2.0, 192.0) as i32,
        SmudgeMode::Dulling => ((max_radius * settings.smudge_radius.max(0.05)).ceil() as i32).clamp(2, 192),
        SmudgeMode::Smearing => ((max_radius * std::f32::consts::SQRT_2).ceil() as i32).clamp(2, 192),
    };
    let outer = bounds.inflate(halo);
    (bounds, outer)
}

/// Apply a Color Smudge / Blender stroke to a depth- and colour-general document [`Surface`].
///
/// Pass `sample_source = Some(composite)` when `smudge_settings.sample_all_layers` is enabled
/// (e.g., a flattened composite of visible layers); when `None`, samples from `surface` directly.
/// Returns the damaged rectangle.
pub fn apply_smudge_stroke(
    surface: &mut Surface,
    sample_source: Option<&Surface>,
    stroke: &Stroke,
    smudge_settings: &SmudgeSettings,
    fg_color: [f32; 4],
) -> Rect {
    apply_smudge_stroke_masked(surface, sample_source, stroke, smudge_settings, fg_color, None, false)
}

/// [`apply_smudge_stroke`] with optional selection mask and layer transparency lock.
pub fn apply_smudge_stroke_masked(
    surface: &mut Surface,
    sample_source: Option<&Surface>,
    stroke: &Stroke,
    smudge_settings: &SmudgeSettings,
    fg_color: [f32; 4],
    selection: Option<&Surface>,
    lock_transparency: bool,
) -> Rect {
    let settings = smudge_settings.sanitized();
    let (bounds, outer) = smudge_stroke_read_bounds(stroke, &settings);
    if bounds.is_empty() || outer.is_empty() {
        return Rect::EMPTY;
    }
    let outer_pixels = u64::from(outer.width()).saturating_mul(u64::from(outer.height()));
    if outer_pixels == 0 || outer_pixels > MAX_SURFACE_PIXELS {
        return Rect::EMPTY;
    }

    // Read the target layer and optional sampling source into premultiplied working RGBA `[f32; 4]`
    // buffers so `sample_source` never bakes into `target_layer`.
    let pixel_count = outer_pixels as usize;
    let read_premul = |s: &Surface| -> Option<SmudgeCanvas> {
        let fmt = s.format();
        let ch = fmt.channels();
        let raw = s.read_region(outer);
        let mut premul = Vec::with_capacity(pixel_count);
        for px in raw.chunks_exact(ch) {
            premul.push(premultiply_rgba(to_rgba(&fmt, px)));
        }
        SmudgeCanvas::new(outer, premul)
    };
    let Some(target_canvas) = read_premul(surface) else {
        return Rect::EMPTY;
    };
    let sample_canvas = match sample_source {
        Some(src_surf) => {
            let Some(sc) = read_premul(src_surf) else {
                return Rect::EMPTY;
            };
            Some(sc)
        }
        None => None,
    };

    // Run full stroke through the shared streaming session with opacity=1.0 internally, then mix
    // onto `surface` using stroke opacity × selection (exact single-pass conversion back to native
    // format so untouched pixels are never round-tripped).
    let mut work_brush = stroke.brush.clone();
    let stroke_opacity = if work_brush.opacity.is_finite() { work_brush.opacity.clamp(0.0, 1.0) } else { 1.0 };
    work_brush.opacity = 1.0;

    let mut session = SmudgeSession::with_sample_source(target_canvas, sample_canvas, &work_brush, settings, fg_color, 1.0);
    session.push_points(&stroke.points);
    session.finish();

    let dirty = session.dirty_bounds().intersect(&bounds);
    if dirty.is_empty() || stroke_opacity <= 0.0 {
        return Rect::EMPTY;
    }

    let fmt = surface.format();
    let n = fmt.channels();
    let a_idx = alpha_index(&fmt);
    let mut target_data = surface.read_region(dirty);
    let sel_data = selection.map(|s| s.read_region(dirty));
    let sel_ch = selection.map_or(0, Surface::channels);
    let dw = dirty.width() as usize;
    let ow = outer.width() as usize;
    let mut enc = [0.0f32; 8];
    let mut written = false;

    for y in dirty.y0..dirty.y1 {
        let dy = (y - dirty.y0) as usize;
        let oy = (y - outer.y0) as usize;
        for x in dirty.x0..dirty.x1 {
            let dx = (x - dirty.x0) as usize;
            let ox = (x - outer.x0) as usize;
            let oi = oy * ow + ox;
            let raw_m = session.touched_mask.get(oi).copied().unwrap_or(0.0);
            if raw_m <= 1e-6 {
                continue;
            }
            let sel = match &sel_data {
                Some(sd) if sel_ch > 0 => sd.get((dy * dw + dx) * sel_ch).copied().unwrap_or(0.0).clamp(0.0, 1.0),
                _ => 1.0,
            };
            let m = (raw_m * stroke_opacity * sel).clamp(0.0, 1.0);
            if m <= 1e-6 {
                continue;
            }
            let acc = session.patch_accum.get(oi).copied().unwrap_or([0.0; 4]);
            let inv_m = 1.0 / raw_m;
            let q = [acc[0] * inv_m, acc[1] * inv_m, acc[2] * inv_m, acc[3] * inv_m];

            let ti = (dy * dw + dx) * n;
            let Some(px) = target_data.get_mut(ti..ti + n) else { continue };
            let dst_straight = to_rgba(&fmt, px);

            let out_straight = if lock_transparency && a_idx.is_some() {
                if dst_straight[3] <= 0.0 {
                    continue;
                }
                let q_straight = unpremultiply_rgba(q);
                let k = (m * q_straight[3]).clamp(0.0, 1.0);
                [
                    dst_straight[0] + (q_straight[0] - dst_straight[0]) * k,
                    dst_straight[1] + (q_straight[1] - dst_straight[1]) * k,
                    dst_straight[2] + (q_straight[2] - dst_straight[2]) * k,
                    dst_straight[3],
                ]
            } else {
                let dst_premul = premultiply_rgba(dst_straight);
                let out_premul = lerp4(dst_premul, q, m);
                let mut s = unpremultiply_rgba(out_premul);
                if a_idx.is_none() {
                    s[3] = 1.0;
                }
                s
            };
            from_rgba_into(&fmt, out_straight, &mut enc);
            if let Some(slice) = enc.get(..n) {
                px.copy_from_slice(slice);
            }
            written = true;
        }
    }

    if written {
        surface.write_region(dirty, &target_data);
        dirty
    } else {
        Rect::EMPTY
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::{blender_presets, find};
    use photocraft_color::PixelFormat;

    fn line_points(x0: f64, y0: f64, x1: f64, y1: f64, steps: usize) -> Vec<StrokePoint> {
        let n = steps.max(1);
        (0..=n)
            .map(|i| {
                let t = i as f64 / n as f64;
                StrokePoint::new(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t, 1.0)
            })
            .collect()
    }

    fn make_canvas(w: i32, h: i32, f: impl Fn(i32, i32) -> [f32; 4]) -> SmudgeCanvas {
        let rect = Rect::new(0, 0, w, h);
        let mut straight = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                straight.push(f(x, y));
            }
        }
        SmudgeCanvas::from_straight_rgba(rect, &straight).unwrap()
    }

    #[test]
    fn premultiplied_alpha_safety_zero_dark_fringes_and_alpha_spread() {
        for mode in [SmudgeMode::Blur, SmudgeMode::Dulling, SmudgeMode::Smearing] {
            // Left half: pure opaque red [1, 0, 0, 1]; right half: fully transparent [0, 0, 0, 0].
            let canvas = make_canvas(140, 80, |x, _| if x < 55 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 0.0, 0.0] });
            let brush = BrushSettings { size: 32.0, hardness: 0.25, spacing: 0.10, pressure_size: false, ..Default::default() };
            let settings = SmudgeSettings { mode, smudge_length: 0.78, smudge_radius: 0.65, color_rate: 0.0, blur_strength: None, sample_all_layers: false };

            // 1. Stroke from opaque red into transparency.
            let mut session = SmudgeSession::new(canvas.clone(), &brush, settings, [0.0, 0.0, 0.0, 1.0]);
            let pts = line_points(35.0, 40.0, 105.0, 40.0, 24);
            assert!(session.push_points(&pts).is_some());
            session.finish();

            let out = session.canvas();
            let mut spread_into_transparent = 0usize;
            for y in 0..80 {
                for x in 0..140 {
                    let p = out.pixel(x, y);
                    assert!(p[3] >= -1e-6 && p[3] <= 1.0 + 1e-6, "{mode:?} ({x},{y}) alpha out of range: {p:?}");
                    assert!(p[0] <= p[3] + 1e-5 && p[1] <= p[3] + 1e-5 && p[2] <= p[3] + 1e-5, "{mode:?} ({x},{y}) premul violation: {p:?}");
                    if p[3] > 0.01 {
                        let straight = unpremultiply_rgba(p);
                        assert!(
                            straight[0] >= 0.95 && straight[1] <= 0.02 && straight[2] <= 0.02,
                            "{mode:?} ({x},{y}) dark fringe detected: premul={p:?} straight={straight:?}"
                        );
                    }
                    if x >= 55 && p[3] > 0.05 && p[3] < 0.98 {
                        spread_into_transparent += 1;
                    }
                }
            }
            assert!(spread_into_transparent > 30, "{mode:?}: expected smooth alpha spread into transparent space, got {spread_into_transparent} px");

            // 2. Stroke from transparency BACK into opaque red: reduces peak alpha on the edge with zero dark fringe.
            let mut back_session = SmudgeSession::new(canvas, &brush, settings, [0.0, 0.0, 0.0, 1.0]);
            let back_pts = line_points(85.0, 40.0, 25.0, 40.0, 24);
            back_session.push_points(&back_pts);
            back_session.finish();
            let back_out = back_session.canvas();
            let mut attenuated_edge = 0usize;
            for y in 24..56 {
                for x in 35..55 {
                    let p = back_out.pixel(x, y);
                    if p[3] > 0.01 {
                        let straight = unpremultiply_rgba(p);
                        assert!(straight[0] >= 0.95 && straight[1] <= 0.02 && straight[2] <= 0.02, "{mode:?} reverse ({x},{y}) dark fringe: {straight:?}");
                    }
                    if p[3] < 0.95 {
                        attenuated_edge += 1;
                    }
                }
            }
            assert!(attenuated_edge > 20, "{mode:?}: expected alpha reduction on red edge, got {attenuated_edge} px");
        }
    }

    #[test]
    fn extract_blend_patch_matches_live_session_via_replace_lerp_for_all_modes() {
        for mode in [SmudgeMode::Blur, SmudgeMode::Dulling, SmudgeMode::Smearing] {
            for opacity in [1.0f32, 0.55] {
                // Canvas with opaque red/blue blocks, a translucent green band, and transparent space.
                let canvas = make_canvas(140, 96, |x, y| {
                    if x < 45 {
                        if y < 48 { [1.0, 0.1, 0.05, 1.0] } else { [0.1, 0.2, 0.95, 1.0] }
                    } else if x < 85 {
                        [0.15, 0.85, 0.35, 0.5]
                    } else {
                        [0.0, 0.0, 0.0, 0.0]
                    }
                });
                let orig_rgba8 = canvas.to_premul_rgba8();
                let brush = BrushSettings { size: 30.0, hardness: 0.3, spacing: 0.10, opacity, pressure_size: false, ..Default::default() };
                let settings =
                    SmudgeSettings { mode, smudge_length: 0.76, smudge_radius: 0.55, color_rate: 0.12, blur_strength: None, sample_all_layers: false };
                let fg = [0.95, 0.75, 0.1, 1.0];

                // Stroke crossing opaque -> translucent -> transparent, then curving back from
                // transparent -> opaque so both alpha spread AND alpha reduction are exercised.
                let mut pts = line_points(25.0, 30.0, 110.0, 45.0, 20);
                pts.extend(line_points(110.0, 45.0, 30.0, 68.0, 20).into_iter().skip(1));

                // Incremental chunked streaming session.
                let mut session = SmudgeSession::new(canvas.clone(), &brush, settings, fg);
                for chunk in pts.chunks(5) {
                    session.push_points(chunk);
                }
                session.finish();

                // Verify chunked streaming matches single-shot streaming identically.
                let mut oneshot = SmudgeSession::new(canvas.clone(), &brush, settings, fg);
                oneshot.push_points(&pts);
                oneshot.finish();
                for (a, b) in session.canvas().pixels().iter().zip(oneshot.canvas().pixels()) {
                    for c in 0..4 {
                        assert!((a[c] - b[c]).abs() < 1e-5, "{mode:?} op={opacity} streaming drift: {a:?} vs {b:?}");
                    }
                }

                // Extract tightly cropped PatchKind::Blend payload.
                let (patch_rect, patch_rgba8, mask_u8) = session.extract_blend_patch().expect("non-empty blend patch");
                let (pw, ph) = (patch_rect.width() as usize, patch_rect.height() as usize);
                assert_eq!(mask_u8.len(), pw * ph);
                assert_eq!(patch_rgba8.len(), pw * ph * 4);

                // Verify tight cropping: all 4 edges contain at least one non-zero mask pixel.
                assert!((0..pw).any(|x| mask_u8[x] > 0), "{mode:?}: top row empty");
                assert!((0..pw).any(|x| mask_u8[(ph - 1) * pw + x] > 0), "{mode:?}: bottom row empty");
                assert!((0..ph).any(|y| mask_u8[y * pw] > 0), "{mode:?}: left col empty");
                assert!((0..ph).any(|y| mask_u8[y * pw + (pw - 1)] > 0), "{mode:?}: right col empty");

                // Every extracted pixel respects premultiplied invariant.
                for px in patch_rgba8.as_chunks::<4>().0 {
                    assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3], "{mode:?}: invalid premul patch px {px:?}");
                }

                // Reconstruct via exact replace-lerp: out = dst * (1 - m) + patch_premul * m.
                let mut reconstructed = orig_rgba8.clone();
                apply_blend_patch(&mut reconstructed, canvas.rect(), patch_rect, &patch_rgba8, &mask_u8);
                let live_rgba8 = session.canvas().to_premul_rgba8();

                let mut max_err = 0u8;
                let mut alpha_reduced = 0usize;
                let mut alpha_spread = 0usize;
                for i in 0..(140 * 96) {
                    let o_a = orig_rgba8[i * 4 + 3];
                    let l_a = live_rgba8[i * 4 + 3];
                    if o_a == 255 && l_a < 240 {
                        alpha_reduced += 1;
                    }
                    if o_a == 0 && l_a > 10 {
                        alpha_spread += 1;
                    }
                    for c in 0..4 {
                        let diff = reconstructed[i * 4 + c].abs_diff(live_rgba8[i * 4 + c]);
                        max_err = max_err.max(diff);
                    }
                }
                assert!(max_err <= 2, "{mode:?} op={opacity}: replace-lerp max error {max_err}/255 exceeds 2/255");
                assert!(alpha_spread > 20, "{mode:?} op={opacity}: expected ink pushed into transparent space ({alpha_spread})");
                assert!(alpha_reduced > 10, "{mode:?} op={opacity}: expected alpha reduction on opaque edge ({alpha_reduced})");
            }
        }
    }

    #[test]
    fn preset_blender_blur_melts_edges_with_scalable_radius_beyond_4px() {
        let presets = blender_presets();
        let blur_preset = find(&presets, "Blender Blur").expect("Blender Blur preset");
        let smudge = blur_preset.brush.smudge.expect("Blender Blur has smudge settings");
        assert_eq!(smudge.mode, SmudgeMode::Blur);

        // 1. High-frequency checkerboard variance drops dramatically.
        let checker = make_canvas(140, 100, |x, y| if ((x / 2) + (y / 2)) % 2 == 0 { [0.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] });
        let variance = |c: &SmudgeCanvas| -> f32 {
            let mut sum = 0.0f32;
            let mut sq = 0.0f32;
            let mut n = 0.0f32;
            for y in 42..58 {
                for x in 45..95 {
                    let v = c.pixel(x, y)[0];
                    sum += v;
                    sq += v * v;
                    n += 1.0;
                }
            }
            let mean = sum / n;
            sq / n - mean * mean
        };
        let v0 = variance(&checker);
        let mut s = SmudgeSession::new(checker, &blur_preset.brush, smudge, [0.0; 4]);
        s.push_points(&line_points(30.0, 50.0, 110.0, 50.0, 24));
        s.finish();
        let v1 = variance(s.canvas());
        assert!(v1 < v0 * 0.2, "Blender Blur should melt checkerboard variance: {v0} -> {v1}");

        // 2. Scalable sigma beyond Photoshop's 4 px cap: larger brush produces a much wider transition.
        assert!(blur_sigma(40.0, smudge.smudge_radius) > 10.0);
        let step = make_canvas(200, 140, |x, _| if x < 100 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
        let transition_width = |size: f32| -> usize {
            let mut b = blur_preset.brush.clone();
            b.size = size;
            let mut sess = SmudgeSession::new(step.clone(), &b, smudge, [0.0; 4]);
            sess.push_points(&line_points(100.0, 25.0, 100.0, 115.0, 24));
            sess.finish();
            (60..140)
                .filter(|&x| {
                    let r = sess.canvas().pixel(x, 70)[0];
                    r > 0.08 && r < 0.92
                })
                .count()
        };
        let narrow = transition_width(16.0);
        let wide = transition_width(88.0);
        assert!(wide >= 14 && wide > narrow * 2, "Blender Blur transition must scale well beyond 4 px: narrow={narrow}, wide={wide}");
    }

    #[test]
    fn preset_blender_basic_smoothly_pulls_and_softens_gradient() {
        let presets = blender_presets();
        let basic = find(&presets, "Blender Basic").expect("Blender Basic preset");
        let smudge = basic.brush.smudge.expect("Blender Basic smudge");
        assert_eq!(smudge.mode, SmudgeMode::Dulling);

        let step = make_canvas(160, 80, |x, _| if x < 60 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
        let mut s = SmudgeSession::new(step, &basic.brush, smudge, [0.0; 4]);
        s.push_points(&line_points(35.0, 40.0, 125.0, 40.0, 28));
        s.finish();

        // Red pulled smoothly into the blue side and decays monotonically with distance.
        let r65 = s.canvas().pixel(65, 40)[0];
        let r80 = s.canvas().pixel(80, 40)[0];
        let r105 = s.canvas().pixel(105, 40)[0];
        assert!(r65 > 0.30, "red pulled across edge: r65={r65}");
        assert!(r65 > r80 && r80 > r105, "gradient should decay smoothly: {r65} > {r80} > {r105}");
        // Hard 1.0 jump at x=59..60 is softened to a gentle step.
        let jump = (s.canvas().pixel(59, 40)[0] - s.canvas().pixel(60, 40)[0]).abs();
        assert!(jump < 0.25, "edge step should be softened: jump={jump}");
    }

    #[test]
    fn preset_blender_knife_edge_produces_sharp_directional_smear_aligned_to_stroke() {
        let presets = blender_presets();
        let knife = find(&presets, "Blender Knife Edge").expect("Blender Knife Edge preset");
        let smudge = knife.brush.smudge.expect("Blender Knife Edge smudge");
        assert_eq!(smudge.mode, SmudgeMode::Smearing);

        // Horizontal stroke across vertical red|white edge: smears along X, stays razor-narrow in Y.
        let h_canvas = make_canvas(160, 120, |x, _| if x < 60 { [1.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] });
        let mut hs = SmudgeSession::new(h_canvas, &knife.brush, smudge, [0.0; 4]);
        hs.push_points(&line_points(35.0, 60.0, 125.0, 60.0, 32));
        hs.finish();

        // Strong smear along stroke centreline (y=60) far into white (x=80), untouched just 6 px away (y=53, y=67).
        assert!(hs.canvas().pixel(80, 60)[1] < 0.65, "horizontal knife smears red into white: {:?}", hs.canvas().pixel(80, 60));
        assert!(hs.canvas().pixel(80, 52)[1] > 0.98 && hs.canvas().pixel(80, 68)[1] > 0.98, "sharp perpendicular edge on horizontal stroke");

        // Vertical stroke across horizontal red|white edge: rotates 90° with Control::Direction!
        let v_canvas = make_canvas(120, 160, |_, y| if y < 60 { [1.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] });
        let mut vs = SmudgeSession::new(v_canvas, &knife.brush, smudge, [0.0; 4]);
        vs.push_points(&line_points(60.0, 35.0, 60.0, 125.0, 32));
        vs.finish();

        assert!(vs.canvas().pixel(60, 80)[1] < 0.65, "vertical knife smears red into white: {:?}", vs.canvas().pixel(60, 80));
        assert!(vs.canvas().pixel(52, 80)[1] > 0.98 && vs.canvas().pixel(68, 80)[1] > 0.98, "sharp perpendicular edge on vertical stroke");
    }

    #[test]
    fn preset_blender_textured_soft_exhibits_spatial_grain_variance() {
        let presets = blender_presets();
        let textured = find(&presets, "Blender Textured Soft").expect("Blender Textured Soft preset");
        let smudge = textured.brush.smudge.expect("Blender Textured Soft smudge");
        assert_eq!(smudge.mode, SmudgeMode::Smearing);
        assert!(textured.brush.texture.enabled);

        let canvas = make_canvas(160, 100, |x, _| if x < 60 { [1.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] });
        let pts = line_points(40.0, 50.0, 115.0, 50.0, 24);

        let mut tex_sess = SmudgeSession::new(canvas.clone(), &textured.brush, smudge, [0.0; 4]);
        tex_sess.push_points(&pts);
        tex_sess.finish();

        // Untextured smooth round control with identical smudge parameters.
        let mut smooth_brush = textured.brush.clone();
        smooth_brush.tip = crate::TipShape::Round;
        smooth_brush.hardness = 0.25;
        smooth_brush.texture.enabled = false;
        let mut smooth_sess = SmudgeSession::new(canvas, &smooth_brush, smudge, [0.0; 4]);
        smooth_sess.push_points(&pts);
        smooth_sess.finish();

        // Measure local pixel-to-pixel grain gradient (average |g(x,y) - g(x+1,y)| + |g(x,y) - g(x,y+1)|)
        // inside the blended zone x=64..92, y=38..62.
        let grain = |c: &SmudgeCanvas| -> f32 {
            let mut acc = 0.0f32;
            let mut n = 0.0f32;
            for y in 38..62 {
                for x in 64..92 {
                    let v = c.pixel(x, y)[1];
                    let vx = c.pixel(x + 1, y)[1];
                    let vy = c.pixel(x, y + 1)[1];
                    acc += (v - vx).abs() + (v - vy).abs();
                    n += 1.0;
                }
            }
            acc / n
        };
        let tex_grain = grain(tex_sess.canvas());
        let smooth_grain = grain(smooth_sess.canvas());
        assert!(
            tex_grain > 0.015 && tex_grain > smooth_grain * 1.6,
            "Blender Textured Soft must show measurable spatial texture grain: textured={tex_grain}, smooth={smooth_grain}"
        );
    }

    #[test]
    fn preset_blender_rake_creates_multi_bristle_parallel_streak_peaks() {
        let presets = blender_presets();
        let rake = find(&presets, "Blender Rake").expect("Blender Rake preset");
        let smudge = rake.brush.smudge.expect("Blender Rake smudge");
        assert_eq!(smudge.mode, SmudgeMode::Smearing);

        let count_peaks = |profile: &[f32]| -> usize {
            // Count distinct streak peaks where signal rises above 0.15 and is separated by valleys < peak - 0.08.
            let mut peaks = 0usize;
            let mut in_peak = false;
            let mut peak_max = 0.0f32;
            for &v in profile {
                if !in_peak {
                    if v > 0.15 {
                        in_peak = true;
                        peak_max = v;
                    }
                } else if v > peak_max {
                    peak_max = v;
                } else if v < peak_max - 0.08 {
                    peaks += 1;
                    in_peak = false;
                    peak_max = 0.0;
                }
            }
            if in_peak && peak_max > 0.15 {
                peaks += 1;
            }
            peaks
        };

        // 1. Horizontal stroke across vertical red|blue edge -> distinct red peaks along perpendicular Y cross-section.
        let h_canvas = make_canvas(160, 128, |x, _| if x < 58 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
        let mut hs = SmudgeSession::new(h_canvas, &rake.brush, smudge, [0.0; 4]);
        hs.push_points(&line_points(34.0, 64.0, 120.0, 64.0, 30));
        hs.finish();

        let y_profile: Vec<f32> = (20..108).map(|y| hs.canvas().pixel(76, y)[0]).collect();
        let h_peaks = count_peaks(&y_profile);
        assert!(h_peaks >= 4, "Blender Rake horizontal stroke must create multi-bristle parallel streak peaks, got {h_peaks} (profile={y_profile:?})");

        // 2. Vertical stroke across horizontal red|blue edge -> distinct red peaks along perpendicular X cross-section.
        let v_canvas = make_canvas(128, 160, |_, y| if y < 58 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
        let mut vs = SmudgeSession::new(v_canvas, &rake.brush, smudge, [0.0; 4]);
        vs.push_points(&line_points(64.0, 34.0, 64.0, 120.0, 30));
        vs.finish();

        let x_profile: Vec<f32> = (20..108).map(|x| vs.canvas().pixel(x, 76)[0]).collect();
        let v_peaks = count_peaks(&x_profile);
        assert!(v_peaks >= 4, "Blender Rake vertical stroke must rotate and create multi-bristle streak peaks, got {v_peaks}");
    }

    #[test]
    fn apply_smudge_stroke_works_across_depths_color_models_selection_and_sample_source() {
        let brush = BrushSettings { size: 18.0, hardness: 0.4, spacing: 0.1, pressure_size: false, ..Default::default() };
        let stroke = Stroke { brush, points: line_points(18.0, 20.0, 62.0, 20.0, 16) };
        let settings = SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.80,
            smudge_radius: 0.45,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: false,
        };

        for fmt in [PixelFormat::RGBA8, PixelFormat::RGBA16, PixelFormat::RGBA32F, PixelFormat::GRAYA8, PixelFormat::CMYKA8] {
            let mut s = Surface::new(fmt);
            let mut red = [0.0f32; 8];
            let mut blue = [0.0f32; 8];
            from_rgba_into(&fmt, [1.0, 1.0, 1.0, 1.0], &mut red);
            from_rgba_into(&fmt, [0.0, 0.0, 0.0, 1.0], &mut blue);
            let n = fmt.channels();
            s.fill_rect(Rect::new(0, 0, 32, 40), &red[..n]);
            s.fill_rect(Rect::new(32, 0, 80, 40), &blue[..n]);

            let dmg = apply_smudge_stroke(&mut s, None, &stroke, &settings, [0.0, 0.0, 0.0, 1.0]);
            assert!(!dmg.is_empty(), "{fmt:?}");
            let dragged = s.rgba(40, 20)[0];
            assert!(dragged > 0.15, "{fmt:?}: expected white dragged into black: {dragged}");
        }

        // Selection and lock_transparency honoured.
        let mut s = Surface::new(PixelFormat::RGBA8);
        s.fill_rect(Rect::new(0, 0, 32, 40), &[1.0, 0.0, 0.0, 1.0]);
        s.fill_rect(Rect::new(32, 0, 80, 40), &[0.0, 0.0, 1.0, 1.0]);
        let mut sel = Surface::new(PixelFormat::GRAY8);
        sel.fill_rect(Rect::new(0, 0, 45, 40), &[1.0]);
        apply_smudge_stroke_masked(&mut s, None, &stroke, &settings, [0.0; 4], Some(&sel), false);
        assert!(s.rgba(40, 20)[0] > 0.15, "inside selection smudged");
        assert!(s.rgba(52, 20)[0] < 0.01, "outside selection untouched");

        // sample_source deposits onto an empty layer.
        let mut composite = Surface::new(PixelFormat::RGBA8);
        composite.fill_rect(Rect::new(0, 0, 32, 40), &[1.0, 0.0, 0.0, 1.0]);
        composite.fill_rect(Rect::new(32, 0, 80, 40), &[0.0, 1.0, 0.0, 1.0]);
        let mut empty_layer = Surface::new(PixelFormat::RGBA8);
        let dmg = apply_smudge_stroke(&mut empty_layer, Some(&composite), &stroke, &settings, [0.0; 4]);
        assert!(!dmg.is_empty());
        assert!(empty_layer.rgba(40, 20)[3] > 0.5 && empty_layer.rgba(40, 20)[0] > 0.15);
        assert_eq!(empty_layer.rgba(40, 2)[3], 0.0);
    }

    #[test]
    fn smudge_settings_serde_backward_compat_and_adversarial_safety() {
        // Default BrushSettings omits `smudge` completely in JSON.
        let def_json = serde_json::to_string(&BrushSettings::default()).unwrap();
        assert!(!def_json.contains("smudge"), "default BrushSettings must omit smudge field: {def_json}");

        // Legacy BrushSettings JSON without `smudge` deserializes cleanly.
        let legacy: BrushSettings = serde_json::from_str(r#"{"size": 24, "hardness": 0.5}"#).unwrap();
        assert!(legacy.smudge.is_none());

        // SmudgeSettings camelCase round-trip (omitting blurStrength when None).
        let cfg = SmudgeSettings {
            mode: SmudgeMode::Smearing,
            smudge_length: 0.85,
            smudge_radius: 0.25,
            color_rate: 0.1,
            blur_strength: None,
            sample_all_layers: true,
        };
        let j = serde_json::to_value(cfg).unwrap();
        assert_eq!(j["mode"], "smearing");
        assert!((j["smudgeLength"].as_f64().unwrap() - 0.85).abs() < 1e-6);
        assert!((j["smudgeRadius"].as_f64().unwrap() - 0.25).abs() < 1e-6);
        assert!((j["colorRate"].as_f64().unwrap() - 0.10).abs() < 1e-6);
        assert!(j.get("blurStrength").is_none());
        assert_eq!(j["sampleAllLayers"], true);
        let back: SmudgeSettings = serde_json::from_value(j).unwrap();
        assert_eq!(back, cfg);

        // Explicit blurStrength round-trips cleanly.
        let cfg_blur = SmudgeSettings { blur_strength: Some(0.4), ..cfg };
        let j_blur = serde_json::to_value(cfg_blur).unwrap();
        assert!((j_blur["blurStrength"].as_f64().unwrap() - 0.4).abs() < 1e-6);
        let back_blur: SmudgeSettings = serde_json::from_value(j_blur).unwrap();
        assert_eq!(back_blur, cfg_blur);

        // Adversarial NaN/infinite inputs never panic.
        let bad_cfg = SmudgeSettings {
            mode: SmudgeMode::Blur,
            smudge_length: f32::NAN,
            smudge_radius: f32::INFINITY,
            color_rate: f32::NEG_INFINITY,
            blur_strength: Some(f32::NAN),
            sample_all_layers: false,
        };
        let san = bad_cfg.sanitized();
        assert!(san.smudge_length.is_finite() && san.smudge_radius == 1.0 && san.color_rate == 0.0 && san.blur_strength.is_none());

        let canvas = SmudgeCanvas::filled(Rect::new(0, 0, 32, 32), [0.5, 0.0, 0.0, 0.5]).unwrap();
        let mut sess = SmudgeSession::new(canvas, &BrushSettings::default(), bad_cfg, [f32::NAN, 1.0, 0.0, f32::INFINITY]);
        sess.push_points(&[StrokePoint::new(f64::NAN, 10.0, f32::NAN), StrokePoint::new(10.0, 10.0, 1.0)]);
        sess.finish();
        assert!(SmudgeCanvas::new(Rect::EMPTY, Vec::new()).is_none());
        assert!(SmudgeCanvas::new(Rect::new(0, 0, 4, 4), vec![[0.0; 4]; 3]).is_none());
    }

    #[test]
    fn dulling_zero_length_zero_color_rate_is_identity() {
        let canvas = make_canvas(80, 80, |x, y| if (x + y) % 2 == 0 { [1.0, 0.1, 0.05, 1.0] } else { [0.05, 0.2, 0.95, 1.0] });
        let brush = BrushSettings { size: 28.0, hardness: 0.4, spacing: 0.10, pressure_size: false, ..Default::default() };
        let settings = SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.0,
            smudge_radius: 0.85,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: false,
        };
        let mut session = SmudgeSession::new(canvas.clone(), &brush, settings, [0.0, 1.0, 0.0, 1.0]);
        assert!(session.push_points(&line_points(20.0, 40.0, 60.0, 40.0, 16)).is_none());
        assert!(session.finish().is_none());
        assert_eq!(session.canvas().pixels(), canvas.pixels());
        assert!(session.extract_blend_patch().is_none());
    }

    #[test]
    fn blur_zero_strength_zero_length_is_identity() {
        let canvas = make_canvas(80, 80, |x, y| if ((x / 2) + (y / 2)) % 2 == 0 { [1.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] });
        let brush = BrushSettings { size: 32.0, hardness: 0.3, spacing: 0.12, pressure_size: false, ..Default::default() };
        for blur_strength in [None, Some(0.0)] {
            let settings =
                SmudgeSettings { mode: SmudgeMode::Blur, smudge_length: 0.0, smudge_radius: 0.85, color_rate: 0.0, blur_strength, sample_all_layers: false };
            let mut session = SmudgeSession::new(canvas.clone(), &brush, settings, [0.0, 0.0, 1.0, 1.0]);
            assert!(session.push_points(&line_points(20.0, 40.0, 60.0, 40.0, 16)).is_none());
            assert!(session.finish().is_none());
            assert_eq!(session.canvas().pixels(), canvas.pixels());
        }

        // Decoupled `blur_strength > 0` blurs cleanly even when `smudge_length == 0.0`,
        // without forcing smear drag.
        let blur_only = SmudgeSettings {
            mode: SmudgeMode::Blur,
            smudge_length: 0.0,
            smudge_radius: 0.85,
            color_rate: 0.0,
            blur_strength: Some(0.75),
            sample_all_layers: false,
        };
        let mut s_blur = SmudgeSession::new(canvas.clone(), &brush, blur_only, [0.0; 4]);
        assert!(s_blur.push_points(&line_points(20.0, 40.0, 60.0, 40.0, 16)).is_some());
        s_blur.finish();
        assert_ne!(s_blur.canvas().pixels(), canvas.pixels());
    }

    #[test]
    fn dulling_pickup_varies_spatially_across_edge() {
        // Horizontal multi-color split: top half pure red, bottom half pure green.
        // Dragging horizontally along y=48 (the boundary) with a 44 px Dulling brush
        // must soften the boundary without collapsing top and bottom into uniform flat mud.
        let canvas = make_canvas(140, 96, |_, y| if y < 48 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 1.0, 0.0, 1.0] });
        let brush = BrushSettings { size: 44.0, hardness: 0.4, spacing: 0.10, pressure_size: false, ..Default::default() };
        let settings = SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.75,
            smudge_radius: 0.45,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: false,
        };
        let mut session = SmudgeSession::new(canvas, &brush, settings, [0.0; 4]);
        session.push_points(&line_points(35.0, 48.0, 105.0, 48.0, 20));
        session.finish();

        // Both top (y=36) and bottom (y=60) are well inside the 44 px brush (radius 22: y=26..70),
        // yet they retain strong distinct red vs green dominance instead of one flat muddy average.
        let top = session.canvas().pixel(70, 36);
        let mid = session.canvas().pixel(70, 48);
        let bot = session.canvas().pixel(70, 60);
        assert!(top[0] > 0.70 && top[1] < 0.30, "top half inside dab must stay predominantly red: {top:?}");
        assert!(bot[1] > 0.70 && bot[0] < 0.30, "bottom half inside dab must stay predominantly green: {bot:?}");
        assert!(mid[0] > 0.20 && mid[1] > 0.20, "boundary transitions softly: {mid:?}");
    }

    #[test]
    fn color_rate_normalized_across_spacing_003_and_025() {
        for mode in [SmudgeMode::Dulling, SmudgeMode::Blur] {
            let base = make_canvas(160, 80, |_, _| [1.0, 0.0, 0.0, 1.0]);
            let settings =
                SmudgeSettings { mode, smudge_length: 0.50, smudge_radius: 0.40, color_rate: 0.25, blur_strength: Some(0.50), sample_all_layers: false };
            let run_spacing = |spacing: f32| -> f32 {
                let brush = BrushSettings { size: 32.0, hardness: 0.5, spacing, pressure_size: false, ..Default::default() };
                let mut sess = SmudgeSession::new(base.clone(), &brush, settings, [0.0, 0.0, 1.0, 1.0]);
                sess.push_points(&line_points(30.0, 40.0, 130.0, 40.0, 40));
                sess.finish();
                sess.canvas().pixel(80, 40)[2]
            };
            let fg_003 = run_spacing(0.03);
            let fg_025 = run_spacing(0.25);
            assert!(fg_003 > 0.15 && fg_025 > 0.15, "{mode:?}: expected visible FG deposit: {fg_003} vs {fg_025}");
            assert!((fg_003 - fg_025).abs() < 0.12, "{mode:?}: color_rate deposit must stay spacing-normalized across 0.03 ({fg_003}) vs 0.25 ({fg_025})");
        }
    }

    #[test]
    fn smudge_session_sample_all_layers_keeps_unstroked_target_transparent() {
        // Backdrop (`sample_source`) has opaque red on left and opaque blue on right.
        // Active `target_layer` starts 100% transparent.
        let rect = Rect::new(0, 0, 140, 80);
        let sample_source = make_canvas(140, 80, |x, _| if x < 55 { [1.0, 0.0, 0.0, 1.0] } else { [0.0, 0.0, 1.0, 1.0] });
        let target_layer = SmudgeCanvas::filled(rect, [0.0, 0.0, 0.0, 0.0]).unwrap();
        let brush = BrushSettings { size: 28.0, hardness: 0.4, spacing: 0.10, pressure_size: false, ..Default::default() };
        let settings = SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.80,
            smudge_radius: 0.45,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: true,
        };
        let mut session = SmudgeSession::with_sample_source(target_layer, Some(sample_source.clone()), &brush, settings, [0.0; 4], 1.0);
        session.push_points(&line_points(35.0, 40.0, 95.0, 40.0, 20));
        session.finish();

        // Stroked area on `target_layer` picks up and blends red into blue.
        let stroked = session.target_layer().pixel(65, 40);
        assert!(stroked[3] > 0.5 && stroked[0] > 0.15, "stroked pixels should receive blended sample_source paint: {stroked:?}");

        // Unstroked pixels on `target_layer` stay 100% transparent `[0, 0, 0, 0]` (never baked!).
        assert_eq!(session.target_layer().pixel(65, 5), [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(session.target_layer().pixel(10, 40), [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(session.target_layer().pixel(130, 70), [0.0, 0.0, 0.0, 0.0]);

        // Extracted blend patch reconstructs `target_layer` over empty transparent base identically.
        let (patch_rect, patch_rgba8, mask_u8) = session.extract_blend_patch().expect("blend patch");
        let mut reconstructed = vec![0u8; (140 * 80 * 4) as usize];
        apply_blend_patch(&mut reconstructed, rect, patch_rect, &patch_rgba8, &mask_u8);
        let live_rgba8 = session.target_layer().to_premul_rgba8();
        let max_err = reconstructed.iter().zip(&live_rgba8).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
        assert!(max_err <= 1, "reconstructed blend patch must match target_layer within 1/255, got {max_err}");
    }

    #[test]
    fn smudge_session_lock_alpha_preserves_alpha_and_skips_transparent_pixels() {
        for mode in [SmudgeMode::Dulling, SmudgeMode::Smearing, SmudgeMode::Blur] {
            // Left band [20..50]: opaque red, middle band [50..80]: 50% blue, outside: transparent [0; 4].
            let canvas = make_canvas(120, 60, |x, y| {
                if (15..45).contains(&y) && (20..50).contains(&x) {
                    [1.0, 0.0, 0.0, 1.0]
                } else if (15..45).contains(&y) && (50..80).contains(&x) {
                    [0.0, 0.0, 1.0, 0.5]
                } else {
                    [0.0, 0.0, 0.0, 0.0]
                }
            });
            let orig = canvas.clone();
            let brush = BrushSettings { size: 24.0, hardness: 0.6, spacing: 0.10, opacity: 0.85, pressure_size: false, ..Default::default() };
            let settings =
                SmudgeSettings { mode, smudge_length: 0.85, smudge_radius: 0.40, color_rate: 0.0, blur_strength: Some(0.85), sample_all_layers: false };
            let mut session = SmudgeSession::new(canvas, &brush, settings, [0.0; 4]).with_lock_alpha(true);
            assert!(session.lock_alpha());
            // Drag from transparent left across red into semi-transparent blue and out into transparent right.
            session.push_points(&line_points(5.0, 30.0, 105.0, 30.0, 30));
            session.finish();

            let mut saw_red_in_blue = false;
            for y in 0..60 {
                for x in 0..120 {
                    let before = orig.pixel(x, y);
                    let after = session.canvas().pixel(x, y);
                    assert!((before[3] - after[3]).abs() <= 1e-5, "{mode:?}: lock_alpha changed alpha at ({x},{y}) from {} to {}", before[3], after[3]);
                    if before[3] <= 1e-6 {
                        assert_eq!(after, [0.0; 4], "{mode:?}: transparent pixel at ({x},{y}) must stay empty");
                    }
                    if y == 30 && (51..65).contains(&x) && after[0] > 0.05 {
                        saw_red_in_blue = true;
                    }
                }
            }
            assert!(saw_red_in_blue, "{mode:?}: expected red to smudge into adjacent semi-transparent blue interior");
            // Dragging strictly over transparent pixels must be a complete no-op.
            let empty_canvas = SmudgeCanvas::filled(Rect::new(0, 0, 40, 40), [0.0; 4]).unwrap();
            let mut empty_sess = SmudgeSession::new(empty_canvas, &brush, settings, [1.0, 0.0, 0.0, 1.0]).with_lock_alpha(true);
            assert!(empty_sess.push_points(&line_points(10.0, 20.0, 30.0, 20.0, 10)).is_none());
            assert!(empty_sess.finish().is_none());
            assert!(empty_sess.extract_blend_patch().is_none());
        }
    }
}
