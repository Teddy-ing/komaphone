//! Deterministic L5 CPU-to-GPU brush dab packing and asset key extraction (`TRL-09-B` + `PERF-09B`).
//!
//! Keeps `photocraft-engine` 100% free of `wgpu` while folding `106`-bit `Double`
//! [`BrushTransform`] coordinates, rotation, flip, pen-tilt projection, roundness, and
//! mip texel scaling into compact per-tile [`GpuDabRecord`] descriptors ready for
//! `ui-egui`'s WebGPU-clean WGSL compute pipeline (`brush_assets.rs` / `brush_shader.rs`).

use super::dab_cache::{DAB_CHUNK, ResolvedStrokeDabs, StrokeDabCache, global_stroke_dab_cache, rects_intersect, resolve_stroke_dabs};
use super::rasterize::{
    BrushTransform, PreparedAssets, ScaledTipProfile, compute_sampled_slice_params, dab_reach_brush_params, hash_pattern, hash_tip, prepare_assets,
};
use super::{MAX_STROKE_DABS, SMALL_TIP_RADIUS};
use crate::Result;
use photocraft_paint::{
    Dab, grid_center,
    tile::{Mips, PatternImage},
};
use photocraft_scene::brush::{BrushBlendMode, BrushMaskMode, BrushTexture, BrushTip, StrokeBrush};
use photocraft_scene::spatial::{TILE_APRON, TILE_LOGICAL, TILE_PHYSICAL, TileKey};
use photocraft_scene::{Double, Stroke};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Public WGSL-aligned bitflags, limits, and stable enum encodings
// ---------------------------------------------------------------------------

/// Dab accumulates into the stroke's `dual` channel rather than primary coverage.
pub const DAB_FLAG_DUAL: u32 = 1 << 0;
/// Dab samples `GpuBrushAssetPool` (`Mips`) via `mip_level`.
pub const DAB_FLAG_SAMPLED: u32 = 1 << 1;
/// Dab evaluates snapped aliased brush cells (Pencil / Pixel Square / aliased sampled).
pub const DAB_FLAG_ALIASED: u32 = 1 << 2;
/// Aliased block square tip (`brush.aliased && brush.square && !sampled`).
pub const DAB_FLAG_SQUARE: u32 = 1 << 3;
/// Small non-aliased Round tip (`rm_phys < 3.0 && subpixel_att >= 1.0`) using 4×4 `SUBPIXEL` SSAA.
pub const DAB_FLAG_SMALL_SSAA: u32 = 1 << 4;
/// Dab tracks `depth = max(depth, clamp(1.0 - rn, 0.0, 1.0))` for Wet Edges.
pub const DAB_FLAG_WET: u32 = 1 << 5;
/// Dab applies per-dab deterministic SplitMix64 `Noise` (`NOISE_SALT`).
pub const DAB_FLAG_NOISE: u32 = 1 << 6;
/// Dab applies per-dab `Texture` (`texture.each_tip`) via `texture_combine`.
pub const DAB_FLAG_TEX_TIP: u32 = 1 << 7;
/// Aliased Round / Square tip zoomed out (`phys_per_brush < 0.75`) using 4×4 `SUBPIXEL` SSAA.
pub const DAB_FLAG_ALIASED_SSAA: u32 = 1 << 8;

/// Stroke erases existing layer alpha (`dst *= 1.0 - k` unless `STROKE_PRESERVE_ALPHA`).
pub const STROKE_ERASE: u32 = 1 << 0;
/// Stroke composites behind existing pixels (`DstOver`, disabled when `STROKE_ERASE` or `STROKE_PRESERVE_ALPHA`).
pub const STROKE_BEHIND: u32 = 1 << 1;
/// Alpha Lock (`preserve_alpha` / `SrcAtop`).
pub const STROKE_PRESERVE_ALPHA: u32 = 1 << 2;
/// Stroke finalizes coverage with `wet_factor(1.0 - depth)`.
pub const STROKE_WET_EDGES: u32 = 1 << 3;
/// Stroke has `dual_brush` active and combines `m` with `dual` via `mask_combine`.
pub const STROKE_HAS_DUAL: u32 = 1 << 4;
/// Stroke applies stroke-level `Texture` (`!each_tip`) via `texture_combine`.
pub const STROKE_HAS_STROKE_TEX: u32 = 1 << 5;
/// Stroke mixes per-dab `ColorDynamics` colors (`per_dab_color && !erase`).
pub const STROKE_PER_DAB_COLOR: u32 = 1 << 6;
/// Stroke applies deterministic SplitMix64 `Dissolve` dithering (`brush.seed`).
pub const STROKE_DISSOLVE: u32 = 1 << 7;
/// Stroke is aliased (`brush.aliased`).
pub const STROKE_ALIASED: u32 = 1 << 8;
/// Live brush Pass L1 (`cs_live_stamp_committed`): stamp into persistent GPU accum buffer without finalizing.
pub const STROKE_LIVE_ACCUM_ONLY: u32 = 1 << 9;

/// Maximum `phys_per_brush` (zoom ratio) executed on the GPU `f32` affine path.
/// Above `4096×` zoom, CPU's `try_accumulate_uniform_dab` runs in `O(1)` (`< 0.01 ms`) with `106`-bit `Double`.
pub const MAX_GPU_PHYS_PER_BRUSH: f32 = 4096.0;

/// Maximum brush-space width across one `260×260` tile before `f32` hash-cell stepping loses integer precision.
pub const MAX_GPU_TILE_BRUSH_SPAN: f64 = 16_777_216.0;

/// Default maximum packed dabs per static tile on desktop adapters.
pub const MAX_GPU_DABS_PER_TILE_DESKTOP: usize = 65_536;

/// Default maximum packed dabs per static tile on conservative adapters.
pub const MAX_GPU_DABS_PER_TILE_CONSERVATIVE: usize = 16_384;

/// Maximum transient non-brush decoded `RgbaFrame` + `GrayFrame` upload bytes per GPU tile (`4 MiB`).
pub const MAX_GPU_RECT_UPLOAD_BYTES: usize = 4 * 1024 * 1024;

/// Maximum legacy (`brush: None`) capsule physical width handled on GPU (`raster_huge_capsule` stays on CPU).
pub const MAX_GPU_LEGACY_CAPSULE_WIDTH: f64 = 2048.0;

/// Stable `0..=32` WGSL switch discriminant matching `crates/scene/src/brush.rs::BrushBlendMode` declaration order.
#[inline]
pub const fn gpu_blend_mode_id(mode: BrushBlendMode) -> u32 {
    match mode {
        BrushBlendMode::Normal => 0,
        BrushBlendMode::Dissolve => 1,
        BrushBlendMode::Darken => 2,
        BrushBlendMode::Multiply => 3,
        BrushBlendMode::ColorBurn => 4,
        BrushBlendMode::LinearBurn => 5,
        BrushBlendMode::DarkerColor => 6,
        BrushBlendMode::Lighten => 7,
        BrushBlendMode::Screen => 8,
        BrushBlendMode::ColorDodge => 9,
        BrushBlendMode::LinearDodge => 10,
        BrushBlendMode::LighterColor => 11,
        BrushBlendMode::Overlay => 12,
        BrushBlendMode::SoftLight => 13,
        BrushBlendMode::HardLight => 14,
        BrushBlendMode::VividLight => 15,
        BrushBlendMode::LinearLight => 16,
        BrushBlendMode::PinLight => 17,
        BrushBlendMode::HardMix => 18,
        BrushBlendMode::Difference => 19,
        BrushBlendMode::Exclusion => 20,
        BrushBlendMode::Subtract => 21,
        BrushBlendMode::Divide => 22,
        BrushBlendMode::Hue => 23,
        BrushBlendMode::Saturation => 24,
        BrushBlendMode::Color => 25,
        BrushBlendMode::Luminosity => 26,
        BrushBlendMode::Reflect => 27,
        BrushBlendMode::Glow => 28,
        BrushBlendMode::Negation => 29,
        BrushBlendMode::Xor => 30,
        BrushBlendMode::PaintNetColorBurn => 31,
        BrushBlendMode::PaintNetColorDodge => 32,
    }
}

/// Stable `0..=9` WGSL switch discriminant matching `crates/scene/src/brush.rs::BrushMaskMode` declaration order.
#[inline]
pub const fn gpu_mask_mode_id(mode: BrushMaskMode) -> u32 {
    match mode {
        BrushMaskMode::Multiply => 0,
        BrushMaskMode::Subtract => 1,
        BrushMaskMode::Darken => 2,
        BrushMaskMode::Overlay => 3,
        BrushMaskMode::ColorDodge => 4,
        BrushMaskMode::ColorBurn => 5,
        BrushMaskMode::LinearBurn => 6,
        BrushMaskMode::HardMix => 7,
        BrushMaskMode::LinearHeight => 8,
        BrushMaskMode::Height => 9,
    }
}

/// Split a two's-complement `i128` into four little-endian `u32` words `[w0, w1, w2, w3]`
/// for exact WGSL `vec4<u32>` 128-bit arithmetic (`world_layer_dither_noise`).
#[inline]
pub const fn i128_to_le_u32x4(v: i128) -> [u32; 4] {
    let b = v.to_le_bytes();
    [
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
    ]
}

/// Exact `(base_wx, base_wy)` little-endian two's-complement `i128` world pixel origin of
/// `tile`'s physical pixel `(0, 0)` (including the `TILE_APRON = 2` apron) for WGSL
/// `world_layer_dither_noise`.
#[inline]
pub const fn tile_dither_world_origin_u32x4(tile: TileKey) -> ([u32; 4], [u32; 4]) {
    let base_wx = tile.tx.wrapping_mul(TILE_LOGICAL as i128).wrapping_sub(TILE_APRON as i128);
    let base_wy = tile.ty.wrapping_mul(TILE_LOGICAL as i128).wrapping_sub(TILE_APRON as i128);
    (i128_to_le_u32x4(base_wx), i128_to_le_u32x4(base_wy))
}

// ---------------------------------------------------------------------------
// Content-addressed asset keys & GPU-ready POD descriptors (Contract A)
// ---------------------------------------------------------------------------

/// Stable content-addressed `blake3` digest identifying one tip mip pyramid or pattern texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GpuAssetKey(pub [u8; 32]);

/// CPU-prepared asset payload uploaded on cache miss into `GpuBrushAssetPool`.
#[derive(Clone, Debug)]
pub enum GpuAssetPayload {
    /// Complete mip pyramid (`levels[0..N]`) from `photocraft_paint::Mips`.
    TipMips(Arc<Mips>),
    /// Level-adjusted (`invert`/`brightness`/`contrast` pre-baked) pattern texture.
    Pattern(Arc<PatternImage>),
}

/// Compute the stable content-addressed key for a procedural or sampled tip (`None` for `BrushTip::Round`).
pub fn gpu_tip_asset_key(tip: &BrushTip) -> Option<GpuAssetKey> {
    if matches!(tip, BrushTip::Round) {
        return None;
    }
    let mut h = blake3::Hasher::new();
    h.update(b"KGPTIP01\0");
    hash_tip(&mut h, tip);
    Some(GpuAssetKey(*h.finalize().as_bytes()))
}

/// Compute the stable content-addressed key for a level-adjusted brush texture pattern.
pub fn gpu_pattern_asset_key(tx: &BrushTexture) -> GpuAssetKey {
    let mut h = blake3::Hasher::new();
    h.update(b"KGPPAT01\0");
    hash_pattern(&mut h, &tx.pattern);
    h.update(&[u8::from(tx.invert)]);
    h.update(&tx.brightness.to_bits().to_le_bytes());
    h.update(&tx.contrast.to_bits().to_le_bytes());
    GpuAssetKey(*h.finalize().as_bytes())
}

/// Pure safe-Rust mirror of WGSL `GpuDab` (`96 bytes`, `6 × vec4`).
///
/// Field conventions by dab mode:
/// - **Non-aliased Round (`!SAMPLED && !ALIASED`)**:
///   - `u0, v0, du_dx, dv_dx, du_dy, dv_dy`: pre-folded `(u * ro, v)` at tile pixel `(0.5, 0.5)` and per-pixel partials.
///   - `p0 = core`, `p1 = shoulder`, `p2 = reach_limit` (`profile.reach + slack` or `small_reach`), `p3 = subpixel_att`, `inv_rm = 1.0 / rm`.
/// - **Non-aliased Sampled (`SAMPLED && !ALIASED`)**:
///   - `u0, v0, du_dx, dv_dx, du_dy, dv_dy`: pre-folded `(txp, typ)` in `[0..tw, 0..th]` at `(0.5, 0.5)` and per-pixel partials.
///   - `p0 = tw`, `p1 = th`, `p2 = 0.0`, `p3 = 0.0`, `mip_level = level`.
/// - **Aliased Square (`ALIASED | SQUARE`, `!SAMPLED`)**:
///   - `u0 = dx0`, `v0 = dy0` (brush displacement from `(cx, cy)` at `(0.5, 0.5)`), `du_dx = dbx`, `dv_dy = dby`.
///   - `p0 = r`, `p1 = cx_frac`, `p2 = cy_frac`, `p3 = ro`.
/// - **Aliased Round (`ALIASED`, `!SQUARE`, `!SAMPLED`)**:
///   - `u0 = dx0`, `v0 = dy0`, `du_dx = m00 * ro`, `du_dy = m01 * ro`, `dv_dx = m10`, `dv_dy = m11`.
///   - `p0 = rm`, `p1 = cx_frac`, `p2 = cy_frac`, `p3 = rm + slack_brush`, `inv_rm = 1.0 / rm`.
/// - **Aliased Sampled (`ALIASED | SAMPLED`)**:
///   - `u0 = dx0`, `v0 = dy0`, `du_dx = m00 * inv_scale`, `du_dy = m01 * inv_scale`, `dv_dx = -(m10 / ro) * inv_scale`, `dv_dy = -(m11 / ro) * inv_scale`.
///   - `p0 = tw`, `p1 = th`, `p2 = cx_frac`, `p3 = cy_frac`, `mip_level = level`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuDabRecord {
    /// Packed tile-local X bounds: `x0 | (x1 << 16)` in `0..=260`.
    pub x0_x1: u32,
    /// Packed tile-local Y bounds: `y0 | (y1 << 16)` in `0..=260`.
    pub y0_y1: u32,
    /// `DAB_FLAG_*` bitmask.
    pub flags: u32,
    /// Selected mip level index (`0..mips.levels.len()`) when `DAB_FLAG_SAMPLED` is set; `0` otherwise.
    pub mip_level: u32,
    pub u0: f32,
    pub v0: f32,
    pub du_dx: f32,
    pub dv_dx: f32,
    pub du_dy: f32,
    pub dv_dy: f32,
    pub alpha: f32,
    pub opacity: f32,
    pub p0: f32,
    pub p1: f32,
    pub p2: f32,
    pub p3: f32,
    pub color: [f32; 4],
    pub depth_param: f32,
    pub inv_rm: f32,
    pub aux0: f32,
    pub aux1: f32,
}

/// Packed brush stroke ready for GPU compute rasterization on one `260×260` [`TileKey`].
#[derive(Clone, Debug)]
pub struct GpuTileBrushStroke {
    pub flags: u32,
    pub blend_mode: u32,
    pub dual_mode: u32,
    pub tex_mode: u32,
    pub color: [f32; 4],
    pub opacity: f32,
    pub tex_depth: f32,
    pub dbx: f32,
    pub dby: f32,
    pub tex_origin_x: f32,
    pub tex_origin_y: f32,
    pub tex_step_x: f32,
    pub tex_step_y: f32,
    pub hx0: i32,
    pub hy0: i32,
    pub fx0: f32,
    pub fy0: f32,
    pub seed_lo: u32,
    pub seed_hi: u32,
    pub tile_bx0: f32,
    pub tile_by0: f32,
    pub tip_asset: Option<(GpuAssetKey, GpuAssetPayload)>,
    pub dual_tip_asset: Option<(GpuAssetKey, GpuAssetPayload)>,
    pub tex_asset: Option<(GpuAssetKey, GpuAssetPayload)>,
    pub dabs: Vec<GpuDabRecord>,
}

/// Result of attempting to pack one committed brush stroke for GPU rasterization on a tile.
#[derive(Clone, Debug)]
pub enum GpuStrokePackOutcome {
    /// Stroke has zero dabs intersecting this tile (or is degenerate/transparent).
    Empty,
    /// Stroke is packed and eligible for GPU compute rasterization.
    Ready(Box<GpuTileBrushStroke>),
    /// Stroke hit an explicit precision or budget fallback boundary (`> 4096×` zoom, hash span, or `max_dabs`).
    FallbackCpu,
}

/// Incremental committed delta + ephemeral smoothing tail of a live brush stroke for one tile (`PERF-09B`).
#[derive(Clone, Debug)]
pub struct GpuLiveTileDelta {
    /// Stroke parameters carrying only the **newly committed** delta dabs in `stroke_params.dabs`.
    pub stroke_params: GpuTileBrushStroke,
    /// Ephemeral smoothing catch-up / first-dab tail dabs (stamped in registers in Pass L2 without mutating GPU accum).
    pub tail_dabs: Vec<GpuDabRecord>,
    /// Cumulative primary committed dabs consumed (`next_applied_committed + next_applied_duals == total committed_dabs`).
    pub next_applied_committed: usize,
    /// Cumulative dual committed dabs consumed.
    pub next_applied_duals: usize,
    /// Monotonic `LiveTileBrush::lod_epoch()` at extraction time.
    pub lod_epoch: u64,
    /// Monotonic `LiveTileBrush::tail_rev()` at extraction time.
    pub tail_rev: u64,
}

/// Result of extracting a live brush GPU delta for one tile (`PERF-09B`).
#[derive(Clone, Debug)]
pub enum GpuLiveDeltaOutcome {
    /// Stroke has never touched this tile (`applied == 0`, zero committed delta dabs, zero tail dabs).
    Empty,
    /// Live stroke delta is ready for GPU Pass L1 (`cs_live_stamp_committed`) + Pass L2 (`cs_live_finalize_and_composite`).
    Ready(Box<GpuLiveTileDelta>),
    /// Live stroke exceeded GPU precision/budget bounds for this tile; fall back to CPU live path.
    FallbackCpu,
}

// ---------------------------------------------------------------------------
// Core packing logic shared by static tile baking & PERF-09B live brushes
// ---------------------------------------------------------------------------

/// Verify whether `xf` satisfies Section 4.5 GPU `f32` precision bounds.
#[inline]
pub(super) fn check_transform_gpu_eligible(xf: &BrushTransform) -> bool {
    if xf.phys_w != TILE_PHYSICAL || xf.phys_h != TILE_PHYSICAL {
        return false;
    }
    if !xf.phys_per_brush.is_finite()
        || xf.phys_per_brush <= 0.0
        || xf.phys_per_brush > MAX_GPU_PHYS_PER_BRUSH
        || !xf.brush_per_phys_x.is_finite()
        || !xf.brush_per_phys_y.is_finite()
        || xf.brush_per_phys_x <= 0.0
        || xf.brush_per_phys_y <= 0.0
    {
        return false;
    }
    let max_tile_span = f64::from(TILE_PHYSICAL) * xf.brush_per_phys_x.max(xf.brush_per_phys_y);
    max_tile_span.is_finite() && max_tile_span < MAX_GPU_TILE_BRUSH_SPAN
}

/// Build the stroke-level GPU parameters + asset handles (with an initially empty `dabs` vec).
pub(super) fn build_gpu_stroke_template(stroke: &Stroke, brush: &StrokeBrush, assets: &PreparedAssets, xf: &BrushTransform) -> Option<GpuTileBrushStroke> {
    if !check_transform_gpu_eligible(xf) {
        return None;
    }
    let erase = stroke.erase;
    let behind = brush.behind && !erase;
    let preserve_alpha = stroke.preserve_alpha;
    let wet_edges = brush.wet_edges;
    let has_dual = brush.dual_brush.is_some();
    let has_stroke_tex = brush.texture.as_ref().is_some_and(|tx| !tx.each_tip) && assets.texture.is_some();
    let per_dab_color = brush.color_dynamics.is_some() && !erase;
    let dissolve = matches!(brush.mode, BrushBlendMode::Dissolve);
    let aliased = brush.aliased;

    let mut flags = 0u32;
    if erase {
        flags |= STROKE_ERASE;
    }
    if behind {
        flags |= STROKE_BEHIND;
    }
    if preserve_alpha {
        flags |= STROKE_PRESERVE_ALPHA;
    }
    if wet_edges {
        flags |= STROKE_WET_EDGES;
    }
    if has_dual {
        flags |= STROKE_HAS_DUAL;
    }
    if has_stroke_tex {
        flags |= STROKE_HAS_STROKE_TEX;
    }
    if per_dab_color {
        flags |= STROKE_PER_DAB_COLOR;
    }
    if dissolve {
        flags |= STROKE_DISSOLVE;
    }
    if aliased {
        flags |= STROKE_ALIASED;
    }

    let blend_mode = gpu_blend_mode_id(brush.mode);
    let dual_mode = brush.dual_brush.as_deref().map_or(0, |db| gpu_mask_mode_id(db.mode));
    let (tex_mode, tex_depth, tex_origin_x, tex_origin_y, tex_step_x, tex_step_y, tex_asset) = match (&brush.texture, assets.texture.as_ref()) {
        (Some(tx), Some(pat)) => {
            let scale = tx.scale.max(0.01);
            let (bx0, by0) = xf.tile_tex_origin(0, 0, pat, scale);
            let inv_s = 1.0 / f64::from(scale);
            let ox = (bx0 * inv_s) as f32;
            let oy = (by0 * inv_s) as f32;
            let sx = (xf.brush_per_phys_x * inv_s) as f32;
            let sy = (xf.brush_per_phys_y * inv_s) as f32;
            if !ox.is_finite() || !oy.is_finite() || !sx.is_finite() || !sy.is_finite() {
                return None;
            }
            let key = gpu_pattern_asset_key(tx);
            (gpu_mask_mode_id(tx.mode), tx.depth.clamp(0.0, 1.0), ox, oy, sx, sy, Some((key, GpuAssetPayload::Pattern(Arc::clone(pat)))))
        }
        _ => (0, 0.0, 0.0, 0.0, 0.0, 0.0, None),
    };

    let (hx0, hy0, fx0, fy0) = if brush.noise || dissolve {
        let (hx, fx, hy, fy) = xf.tile_hash_origin(0, 0);
        let fx_f = fx as f32;
        let fy_f = fy as f32;
        if !fx_f.is_finite() || !fy_f.is_finite() {
            return None;
        }
        (hx, hy, fx_f, fy_f)
    } else {
        (0, 0, 0.0, 0.0)
    };

    let tip_asset = assets.tip.as_ref().and_then(|mips| gpu_tip_asset_key(&brush.tip).map(|k| (k, GpuAssetPayload::TipMips(Arc::clone(mips)))));
    let dual_tip_asset = brush
        .dual_brush
        .as_deref()
        .and_then(|db| assets.dual_tip.as_ref().and_then(|mips| gpu_tip_asset_key(&db.tip).map(|k| (k, GpuAssetPayload::TipMips(Arc::clone(mips))))));

    let half_w = f64::from(xf.phys_w) * 0.5;
    let half_h = f64::from(xf.phys_h) * 0.5;
    let tile_bx0_raw = (xf.cam_bx.value() + (0.5 - half_w) * xf.brush_per_phys_x) as f32;
    let tile_by0_raw = (xf.cam_by.value() + (0.5 - half_h) * xf.brush_per_phys_y) as f32;
    let tile_bx0 = if tile_bx0_raw.is_finite() { tile_bx0_raw } else { 0.0 };
    let tile_by0 = if tile_by0_raw.is_finite() { tile_by0_raw } else { 0.0 };

    let dbx = xf.brush_per_phys_x as f32;
    let dby = xf.brush_per_phys_y as f32;
    if !dbx.is_finite() || !dby.is_finite() {
        return None;
    }

    let seed_lo = brush.seed as u32;
    let seed_hi = (brush.seed >> 32) as u32;

    Some(GpuTileBrushStroke {
        flags,
        blend_mode,
        dual_mode,
        tex_mode,
        // Opacity lives exclusively on `brush.opacity`, matching `StrokeRenderCtx::new`.
        color: [stroke.color.rgba[0], stroke.color.rgba[1], stroke.color.rgba[2], 1.0],
        opacity: brush.opacity.clamp(0.0, 1.0),
        tex_depth,
        dbx,
        dby,
        tex_origin_x,
        tex_origin_y,
        tex_step_x,
        tex_step_y,
        hx0,
        hy0,
        fx0,
        fy0,
        seed_lo,
        seed_hi,
        tile_bx0,
        tile_by0,
        tip_asset,
        dual_tip_asset,
        tex_asset,
        dabs: Vec::new(),
    })
}

/// Outcome of packing one dab against a tile transform.
pub(super) enum PackDabResult {
    /// Dab does not intersect the tile or is invalid/invisible.
    Skip,
    /// Dab packed cleanly for GPU evaluation.
    Packed(GpuDabRecord),
    /// Dab coordinates overflowed `f32` precision bounds; trigger per-tile CPU fallback.
    FallbackCpu,
}

/// Fold one `Dab` (primary or dual) into a tile-local [`GpuDabRecord`] matching `StrokeRenderCtx::prepare_dab`
/// and `DabSampler::sample` verbatim.
pub(super) fn pack_dab_for_gpu(brush: &StrokeBrush, assets: &PreparedAssets, xf: &BrushTransform, d: &Dab, dual: bool) -> PackDabResult {
    if !d.center.x.is_finite()
        || !d.center.y.is_finite()
        || !d.radius.is_finite()
        || d.radius <= 0.0
        || !d.angle.is_finite()
        || !d.roundness.is_finite()
        || !d.alpha.is_finite()
        || !d.opacity.is_finite()
    {
        return PackDabResult::Skip;
    }

    let aliased = brush.aliased && !dual;
    let (cx, cy) = if aliased {
        let (gx, gy) = grid_center(d.center.x, d.center.y, 2.0 * d.radius);
        (f64::from(gx), f64::from(gy))
    } else {
        (d.center.x, d.center.y)
    };
    if !cx.is_finite() || !cy.is_finite() {
        return PackDabResult::FallbackCpu;
    }

    let (hardness, mips_ref, padded_ref) = if dual {
        (brush.dual_brush.as_deref().map_or(1.0, |db| db.hardness), assets.dual_tip.as_deref(), assets.dual_tip_padded.as_deref())
    } else {
        (brush.hardness, assets.tip.as_deref(), assets.tip_padded.as_deref())
    };
    let has_mips = mips_ref.is_some();
    let wet = brush.wet_edges && !dual;
    let noise = brush.noise && !dual;
    let tex_tip = !dual && brush.texture.as_ref().is_some_and(|tx| tx.each_tip) && assets.texture.is_some();

    let fx = if d.flip_x { -1.0_f64 } else { 1.0_f64 };
    let fy = if d.flip_y { -1.0_f64 } else { 1.0_f64 };
    let proj = (!dual && d.proj_scale < 0.999).then(|| {
        let (ps, pc) = f64::from(d.proj_angle).sin_cos();
        (pc, ps, 1.0 / f64::from(d.proj_scale.max(0.05)) - 1.0)
    });

    let r = d.radius;
    let ro = d.roundness.max(0.5 / r).min(1.0);
    let rm_true = (r * ro).max(0.5);
    let rm_phys = rm_true * xf.phys_per_brush;
    let (rm, subpixel_att) = if !aliased && !has_mips && rm_phys < 0.5 && xf.phys_per_brush > 0.0 {
        ((0.5 / xf.phys_per_brush).max(rm_true), (rm_phys / 0.5).clamp(0.0, 1.0))
    } else {
        (rm_true, 1.0)
    };

    let (level, inv_scale, tw, th) = match mips_ref {
        Some(m) => {
            let (w0, h0) = m.levels.first().map_or((1, 1), |(w, h, _)| (*w, *h));
            let big = w0.max(h0) as f32;
            let phys_diam = (2.0 * r * ro.max(0.25) * xf.phys_per_brush).max(1.0);
            (m.level_for(phys_diam), big / (2.0 * r), w0 as f32, h0 as f32)
        }
        None => (0, 1.0, 1.0, 1.0),
    };

    let (sn_f32, cs_f32) = d.angle.sin_cos();
    let sn = f64::from(sn_f32);
    let cs = f64::from(cs_f32);

    // Clip to tile pixel bounds `[x0..x1, y0..y1)`, using tight padded-mip bounds when available.
    let use_tight_sampled = has_mips && !aliased && proj.is_none() && padded_ref.is_some();
    let bbox = if use_tight_sampled
        && let Some(pm_all) = padded_ref
        && let Some(pm) = pm_all.levels.get(level)
    {
        if pm.pfx_min >= pm.pfx_max || pm.pfy_min >= pm.pfy_max {
            return PackDabResult::Skip;
        }
        let sp = compute_sampled_slice_params(pm, tw, th, inv_scale, ro, cs_f32, sn_f32, fx as f32, fy as f32, xf.brush_per_phys_x, xf.brush_per_phys_y);
        xf.clip_dab_rect_xy(cx + sp.dx_c, cy + sp.dy_c, sp.half_bx, sp.half_by)
    } else {
        let reach_b = dab_reach_brush_params(brush, assets, d, dual, xf.phys_per_brush, xf.brush_per_phys_x.max(xf.brush_per_phys_y));
        xf.clip_dab_rect(cx, cy, reach_b)
    };
    let Some((x0, y0, x1, y1)) = bbox else {
        return PackDabResult::Skip;
    };

    // Exact 106-bit Double -> f64 brush displacement at tile pixel `(0.5, 0.5)`.
    let half_w = f64::from(xf.phys_w) * 0.5;
    let half_h = f64::from(xf.phys_h) * 0.5;
    let dab_off_x = xf.cam_bx.sub(Double::scalar(cx)).value();
    let dab_off_y = xf.cam_by.sub(Double::scalar(cy)).value();
    let dbx = xf.brush_per_phys_x;
    let dby = xf.brush_per_phys_y;
    let dx0 = dab_off_x + (0.5 - half_w) * dbx;
    let dy0 = dab_off_y + (0.5 - half_h) * dby;
    if !dx0.is_finite() || !dy0.is_finite() {
        return PackDabResult::FallbackCpu;
    }

    // Build exact 2×2 linear transform `M` mapping `(dx, dy) -> (u, v)` matching `DabSampler::to_tip`:
    //   ux = dx, uy = -dy
    //   [ux', uy'] = (I + k * [ax; ay] * [ax, ay]) * [ux, uy]
    //   u = (ux' * cs + uy' * sn) * fx
    //   v = (-ux' * sn + uy' * cs) * fy
    let (p00, p01, p10, p11) = match proj {
        Some((ax, ay, k)) => (1.0 + k * ax * ax, -(k * ax * ay), k * ax * ay, -(1.0 + k * ay * ay)),
        None => (1.0, 0.0, 0.0, -1.0),
    };
    let m00 = (p00 * cs + p10 * sn) * fx;
    let m01 = (p01 * cs + p11 * sn) * fx;
    let m10 = (-p00 * sn + p10 * cs) * fy;
    let m11 = (-p01 * sn + p11 * cs) * fy;

    let profile = if has_mips { ScaledTipProfile { core: 0.0, shoulder: 1.0, reach: rm } } else { ScaledTipProfile::new(rm, hardness, xf.phys_per_brush) };
    let slack_brush = (0.5 / xf.phys_per_brush.max(1e-6)).min(rm.max(0.5));
    let reach = if aliased || has_mips { rm } else { profile.reach.max(rm) };
    let small = !has_mips && !aliased && rm_phys < SMALL_TIP_RADIUS && subpixel_att >= 1.0;
    let aliased_ssaa = aliased && !has_mips && xf.phys_per_brush < 0.75;
    let is_square = aliased && brush.square && !has_mips;

    let mut flags = 0u32;
    if dual {
        flags |= DAB_FLAG_DUAL;
    }
    if has_mips {
        flags |= DAB_FLAG_SAMPLED;
    }
    if aliased {
        flags |= DAB_FLAG_ALIASED;
    }
    if is_square {
        flags |= DAB_FLAG_SQUARE;
    }
    if small {
        flags |= DAB_FLAG_SMALL_SSAA;
    }
    if wet {
        flags |= DAB_FLAG_WET;
    }
    if noise {
        flags |= DAB_FLAG_NOISE;
    }
    if tex_tip {
        flags |= DAB_FLAG_TEX_TIP;
    }
    if aliased_ssaa {
        flags |= DAB_FLAG_ALIASED_SSAA;
    }

    let ro_f64 = f64::from(ro);
    let inv_scale_f64 = f64::from(inv_scale);
    let cx_frac = (cx - cx.floor()) as f32;
    let cy_frac = (cy - cy.floor()) as f32;
    let inv_rm = if rm > 0.0 { 1.0 / rm } else { 0.0 };

    let (u0, v0, du_dx, dv_dx, du_dy, dv_dy, p0, p1, p2, p3, out_inv_rm) = if is_square {
        // Aliased Square: `(dx, dy)` in brush space + snapped `(cx_frac, cy_frac)`
        (dx0 as f32, dy0 as f32, dbx as f32, 0.0_f32, 0.0_f32, dby as f32, r, cx_frac, cy_frac, ro, 0.0_f32)
    } else if aliased && !has_mips {
        // Aliased Round: `(dx0, dy0)` + 2×2 tip matrix `(m00*ro, m01*ro; m10, m11)`
        let s00 = m00 * ro_f64;
        let s01 = m01 * ro_f64;
        (dx0 as f32, dy0 as f32, s00 as f32, m10 as f32, s01 as f32, m11 as f32, rm, cx_frac, cy_frac, rm + slack_brush, inv_rm)
    } else if aliased && has_mips {
        // Aliased Sampled: `(dx0, dy0)` + 2×2 texel matrix `(m00*inv_scale, m01*inv_scale; -m10/ro*inv_scale, -m11/ro*inv_scale)`
        let s00 = m00 * inv_scale_f64;
        let s01 = m01 * inv_scale_f64;
        let s10 = -(m10 / ro_f64) * inv_scale_f64;
        let s11 = -(m11 / ro_f64) * inv_scale_f64;
        (dx0 as f32, dy0 as f32, s00 as f32, s10 as f32, s01 as f32, s11 as f32, tw, th, cx_frac, cy_frac, 0.0_f32)
    } else if has_mips {
        // Non-aliased Sampled: direct `(txp, typ)` in `[0..tw, 0..th]` at pixel `(0.5, 0.5)`
        let s00 = m00 * inv_scale_f64;
        let s01 = m01 * inv_scale_f64;
        let s10 = -(m10 / ro_f64) * inv_scale_f64;
        let s11 = -(m11 / ro_f64) * inv_scale_f64;
        let tu0 = (s00 * dx0 + s01 * dy0 + 0.5 * f64::from(tw)) as f32;
        let tv0 = (s10 * dx0 + s11 * dy0 + 0.5 * f64::from(th)) as f32;
        (tu0, tv0, (s00 * dbx) as f32, (s10 * dbx) as f32, (s01 * dby) as f32, (s11 * dby) as f32, tw, th, 0.0_f32, 0.0_f32, 0.0_f32)
    } else {
        // Non-aliased Round (including `small` 4×4 SSAA): direct `(u * ro, v)` at pixel `(0.5, 0.5)`
        let s00 = m00 * ro_f64;
        let s01 = m01 * ro_f64;
        let tu0 = (s00 * dx0 + s01 * dy0) as f32;
        let tv0 = (m10 * dx0 + m11 * dy0) as f32;
        let reach_limit = if small { reach + 0.75 * dbx.max(dby) as f32 } else { reach + slack_brush };
        (
            tu0,
            tv0,
            (s00 * dbx) as f32,
            (m10 * dbx) as f32,
            (s01 * dby) as f32,
            (m11 * dby) as f32,
            profile.core,
            profile.shoulder,
            reach_limit,
            subpixel_att,
            inv_rm,
        )
    };

    if ![u0, v0, du_dx, dv_dx, du_dy, dv_dy, p0, p1, p2, p3, out_inv_rm].iter().all(|v| v.is_finite()) {
        return PackDabResult::FallbackCpu;
    }

    let x0_x1 = (x0 & 0xFFFF) | ((x1 & 0xFFFF) << 16);
    let y0_y1 = (y0 & 0xFFFF) | ((y1 & 0xFFFF) << 16);

    PackDabResult::Packed(GpuDabRecord {
        x0_x1,
        y0_y1,
        flags,
        mip_level: if has_mips { level as u32 } else { 0 },
        u0,
        v0,
        du_dx,
        dv_dx,
        du_dy,
        dv_dy,
        alpha: d.alpha,
        opacity: d.opacity,
        p0,
        p1,
        p2,
        p3,
        color: d.color,
        depth_param: if tex_tip { d.depth } else { 0.0 },
        inv_rm: out_inv_rm,
        aux0: 0.0,
        aux1: 0.0,
    })
}

/// Pack one committed brush stroke for GPU compute rasterization on `tile`, reusing the
/// global cross-tile [`StrokeDabCache`] (`SKIP24-01`).
pub fn pack_world_stroke_for_gpu_tile(stroke: &Stroke, tile: TileKey, max_dabs: usize) -> Result<GpuStrokePackOutcome> {
    pack_world_stroke_for_gpu_tile_with_dab_cache(stroke, tile, max_dabs, Some(global_stroke_dab_cache()))
}

/// Explicit dab-cache seam for [`pack_world_stroke_for_gpu_tile`].
pub fn pack_world_stroke_for_gpu_tile_with_dab_cache(
    stroke: &Stroke,
    tile: TileKey,
    max_dabs: usize,
    dab_cache: Option<&StrokeDabCache>,
) -> Result<GpuStrokePackOutcome> {
    let Some(brush) = stroke.brush.as_deref() else {
        return Ok(GpuStrokePackOutcome::Empty);
    };
    if stroke.points.is_empty() || !stroke.width.is_finite() || stroke.width <= 0.0 {
        return Ok(GpuStrokePackOutcome::Empty);
    }
    let Some(xf) = BrushTransform::for_world_tile(stroke, brush, tile)? else {
        return Ok(GpuStrokePackOutcome::Empty);
    };
    if !check_transform_gpu_eligible(&xf) {
        return Ok(GpuStrokePackOutcome::FallbackCpu);
    }
    let assets = prepare_assets(brush)?;
    let Some(resolved) = resolve_stroke_dabs(stroke, brush, dab_cache, None) else {
        return Ok(GpuStrokePackOutcome::Empty);
    };
    let query_rect = xf.query_brush_rect();
    if let ResolvedStrokeDabs::Cached(ref cached) = resolved
        && let Some(qrect) = query_rect
        && !rects_intersect(cached.dabs_aabb, qrect)
    {
        return Ok(GpuStrokePackOutcome::Empty);
    }

    let Some(mut packed) = build_gpu_stroke_template(stroke, brush, &assets, &xf) else {
        return Ok(GpuStrokePackOutcome::FallbackCpu);
    };

    let push_dab = |d: &Dab, dual: bool, out: &mut Vec<GpuDabRecord>| -> Option<()> {
        match pack_dab_for_gpu(brush, &assets, &xf, d, dual) {
            PackDabResult::Skip => Some(()),
            PackDabResult::FallbackCpu => None,
            PackDabResult::Packed(rec) => {
                if out.len() >= max_dabs {
                    return None;
                }
                out.push(rec);
                Some(())
            }
        }
    };

    match &resolved {
        ResolvedStrokeDabs::Cached(cached) => {
            let mut emitted_total = 0usize;
            for (chunk_idx, chunk) in cached.dabs.chunks(DAB_CHUNK).enumerate() {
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
                    if push_dab(d, false, &mut packed.dabs).is_none() {
                        return Ok(GpuStrokePackOutcome::FallbackCpu);
                    }
                }
            }
            for (chunk_idx, chunk) in cached.duals.chunks(DAB_CHUNK).enumerate() {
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
                    if push_dab(d, true, &mut packed.dabs).is_none() {
                        return Ok(GpuStrokePackOutcome::FallbackCpu);
                    }
                }
            }
        }
        ResolvedStrokeDabs::Direct { dabs, duals } => {
            for (d, dual) in dabs.iter().map(|d| (d, false)).chain(duals.iter().map(|d| (d, true))).take(MAX_STROKE_DABS) {
                if push_dab(d, dual, &mut packed.dabs).is_none() {
                    return Ok(GpuStrokePackOutcome::FallbackCpu);
                }
            }
        }
    }

    // If zero primary dabs intersected the tile, coverage is 0 everywhere regardless of dual dabs.
    let any_primary = packed.dabs.iter().any(|rec| (rec.flags & DAB_FLAG_DUAL) == 0);
    if !any_primary {
        return Ok(GpuStrokePackOutcome::Empty);
    }

    Ok(GpuStrokePackOutcome::Ready(Box::new(packed)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world_brush::{LiveTileBrush, to_stroke_brush, world_layer_dither_noise};
    use photocraft_paint::presets;
    use photocraft_scene::brush::{BrushDual, BrushPattern, BrushPatternStyle, BrushTexture, ProceduralTipStyle, StrokeSample};
    use photocraft_scene::spatial::{MAX_TILE_LOD, pixel_ticks, select_target_lod, tile_span};
    use photocraft_scene::{CanvasId, OwnerId, Srgba, StrokeId, Viewport, coordinates};

    fn test_canvas() -> CanvasId {
        CanvasId::new(&"a".repeat(32)).unwrap()
    }

    fn test_owner() -> OwnerId {
        OwnerId::new(&"b".repeat(32)).unwrap()
    }

    fn test_stroke_id(n: u32) -> StrokeId {
        StrokeId::new(&format!("{n:032x}")).unwrap()
    }

    fn make_stroke(brush: StrokeBrush, width: f64, pts: Vec<[f64; 2]>) -> Stroke {
        Stroke {
            id: test_stroke_id(1),
            canvas: test_canvas(),
            owner: test_owner(),
            revision: 1,
            anchor: Default::default(),
            points: pts,
            width,
            color: Srgba { rgba: [0.85, 0.25, 0.15, 0.5] },
            erase: false,
            preserve_alpha: false,
            brush: Some(Box::new(brush)),
            samples: None,
            layer: 0,
        }
    }

    fn tile_at_origin_for_zoom(zoom: f64) -> TileKey {
        let base = Viewport { camera: coordinates::home(test_canvas()), width: 1024, height: 1024 };
        let cam = if (zoom - 1.0).abs() <= 1e-9 { base.camera } else { coordinates::zoom_at(&base, [512.0, 512.0], zoom).unwrap() };
        let view = Viewport { camera: cam, width: 1024, height: 1024 };
        let lod = select_target_lod(&view, 1.0, 64, None).unwrap();
        let center = coordinates::center(&view.camera).unwrap();
        let span = tile_span(lod);
        TileKey { lod, tx: center.x.0.div_euclid(span), ty: center.y.0.div_euclid(span) }
    }

    #[test]
    fn all_62_non_smudge_stock_presets_pack_ready_for_gpu() {
        let all = presets::builtin();
        let mut painting_count = 0usize;
        let tile = tile_at_origin_for_zoom(1.0);
        for preset in &all {
            if preset.brush.smudge.is_some() {
                continue;
            }
            painting_count += 1;
            let brush = to_stroke_brush(&preset.brush, 1.0, false).unwrap();
            let width = f64::from(brush.authored_size).clamp(2.0, 300.0);
            let stroke = make_stroke(brush.clone(), width, vec![[0.0, 0.0], [40.0, 12.0], [80.0, 28.0]]);
            let outcome = pack_world_stroke_for_gpu_tile_with_dab_cache(&stroke, tile, MAX_GPU_DABS_PER_TILE_DESKTOP, None).unwrap();
            match outcome {
                GpuStrokePackOutcome::Ready(packed) => {
                    assert!(!packed.dabs.is_empty(), "preset {} produced zero GPU dabs", preset.name);
                    assert_eq!(packed.color[3], 1.0, "preset {} must keep color[3] == 1.0", preset.name);
                    if !matches!(brush.tip, BrushTip::Round) {
                        assert!(packed.tip_asset.is_some(), "preset {} missing tip_asset", preset.name);
                    }
                    if brush.texture.is_some() {
                        assert!(packed.tex_asset.is_some(), "preset {} missing tex_asset", preset.name);
                    }
                    if let Some(ref db) = brush.dual_brush {
                        assert_ne!(packed.flags & STROKE_HAS_DUAL, 0, "preset {} missing STROKE_HAS_DUAL", preset.name);
                        if !matches!(db.tip, BrushTip::Round) {
                            assert!(packed.dual_tip_asset.is_some(), "preset {} missing dual_tip_asset", preset.name);
                        }
                    }
                }
                other => panic!("preset {} expected Ready, got {:?}", preset.name, other),
            }
        }
        assert_eq!(painting_count, 62, "expected 62 painting stock presets");
    }

    #[test]
    fn blend_and_mask_mode_ids_cover_full_contiguous_ranges() {
        let blend_modes = [
            BrushBlendMode::Normal,
            BrushBlendMode::Dissolve,
            BrushBlendMode::Darken,
            BrushBlendMode::Multiply,
            BrushBlendMode::ColorBurn,
            BrushBlendMode::LinearBurn,
            BrushBlendMode::DarkerColor,
            BrushBlendMode::Lighten,
            BrushBlendMode::Screen,
            BrushBlendMode::ColorDodge,
            BrushBlendMode::LinearDodge,
            BrushBlendMode::LighterColor,
            BrushBlendMode::Overlay,
            BrushBlendMode::SoftLight,
            BrushBlendMode::HardLight,
            BrushBlendMode::VividLight,
            BrushBlendMode::LinearLight,
            BrushBlendMode::PinLight,
            BrushBlendMode::HardMix,
            BrushBlendMode::Difference,
            BrushBlendMode::Exclusion,
            BrushBlendMode::Subtract,
            BrushBlendMode::Divide,
            BrushBlendMode::Hue,
            BrushBlendMode::Saturation,
            BrushBlendMode::Color,
            BrushBlendMode::Luminosity,
            BrushBlendMode::Reflect,
            BrushBlendMode::Glow,
            BrushBlendMode::Negation,
            BrushBlendMode::Xor,
            BrushBlendMode::PaintNetColorBurn,
            BrushBlendMode::PaintNetColorDodge,
        ];
        for (expected, mode) in blend_modes.iter().enumerate() {
            assert_eq!(gpu_blend_mode_id(*mode), expected as u32);
            assert_eq!(gpu_blend_mode_id(*mode), *mode as u32);
        }
        let mask_modes = [
            BrushMaskMode::Multiply,
            BrushMaskMode::Subtract,
            BrushMaskMode::Darken,
            BrushMaskMode::Overlay,
            BrushMaskMode::ColorDodge,
            BrushMaskMode::ColorBurn,
            BrushMaskMode::LinearBurn,
            BrushMaskMode::HardMix,
            BrushMaskMode::LinearHeight,
            BrushMaskMode::Height,
        ];
        for (expected, mode) in mask_modes.iter().enumerate() {
            assert_eq!(gpu_mask_mode_id(*mode), expected as u32);
            assert_eq!(gpu_mask_mode_id(*mode), *mode as u32);
        }
    }

    #[test]
    fn affine_coordinates_match_cpu_to_tip_across_zooms_rotation_flip_and_tilt() {
        let mut brush = StrokeBrush {
            authored_size: 48.0,
            hardness: 0.4,
            spacing: 0.25,
            angle: 37.0,
            roundness: 0.62,
            flip_x: true,
            flip_y: false,
            tip: BrushTip::Procedural { style: ProceduralTipStyle::Rake, size: 64, seed: 3, param: 7 },
            ..Default::default()
        };
        brush.texture = Some(BrushTexture {
            pattern: BrushPattern::Procedural { style: BrushPatternStyle::Canvas, size: 64, seed: 1 },
            scale: 1.5,
            depth: 0.7,
            ..Default::default()
        });
        brush.dual_brush = Some(Box::new(BrushDual {
            mode: BrushMaskMode::Multiply,
            tip: BrushTip::Procedural { style: ProceduralTipStyle::Sponge, size: 64, seed: 19, param: 0 },
            size: 32.0,
            hardness: 1.0,
            roundness: 1.0,
            angle: 0.0,
            spacing: 0.25,
            scatter: 0.0,
            both_axes: false,
            count: 1,
            flip: false,
        }));

        for &zoom in &[1.0_f64, 50.0, 120.0] {
            let tile = tile_at_origin_for_zoom(zoom);
            let mut stroke = make_stroke(brush.clone(), 48.0, vec![[0.0, 0.0], [10.0, 6.0]]);
            stroke.samples = Some(vec![
                StrokeSample { time_ms: 0.0, pressure: 0.9, tilt_x: 0.45, tilt_y: -0.3, rotation: 0.2, wheel: 0.0 },
                StrokeSample { time_ms: 16.0, pressure: 0.9, tilt_x: 0.45, tilt_y: -0.3, rotation: 0.2, wheel: 0.0 },
            ]);
            let xf = BrushTransform::for_world_tile(&stroke, &brush, tile).unwrap().unwrap();
            let assets = prepare_assets(&brush).unwrap();
            let dab = Dab {
                center: photocraft_geom::Point { x: 1.25, y: -0.75 },
                radius: 24.0,
                angle: 0.65,
                roundness: 0.62,
                flip_x: true,
                flip_y: true,
                proj_scale: 0.65,
                proj_angle: -0.4,
                alpha: 0.8,
                opacity: 0.9,
                color: [0.5, 0.2, 0.8, 1.0],
                depth: 0.7,
                index: 0,
                wet: 1.0,
                mix: 1.0,
            };

            let PackDabResult::Packed(rec) = pack_dab_for_gpu(&brush, &assets, &xf, &dab, false) else {
                panic!("expected sampled dab to pack at zoom {zoom}");
            };
            assert_ne!(rec.flags & DAB_FLAG_SAMPLED, 0);
            let tw = rec.p0;
            let th = rec.p1;
            let inv_scale = tw.max(th) / (2.0 * dab.radius);
            let ro = dab.roundness.max(0.5 / dab.radius).min(1.0);
            let (sn, cs) = dab.angle.sin_cos();
            let fx = -1.0_f32;
            let fy = -1.0_f32;
            let (ps, pc) = dab.proj_angle.sin_cos();
            let k = 1.0 / dab.proj_scale.max(0.05) - 1.0;

            let half_w = f64::from(TILE_PHYSICAL) * 0.5;
            let half_h = f64::from(TILE_PHYSICAL) * 0.5;
            let dab_off_x = xf.cam_bx.sub(Double::scalar(dab.center.x)).value();
            let dab_off_y = xf.cam_by.sub(Double::scalar(dab.center.y)).value();

            for &(lx, ly) in &[(0u32, 0u32), (130, 130), (259, 0), (0, 259), (259, 259), (73, 191)] {
                let dx = (dab_off_x + (f64::from(lx) + 0.5 - half_w) * xf.brush_per_phys_x) as f32;
                let dy = (dab_off_y + (f64::from(ly) + 0.5 - half_h) * xf.brush_per_phys_y) as f32;
                let (mut ux, mut uy) = (dx, -dy);
                let t = (ux * pc + uy * ps) * k;
                ux += t * pc;
                uy += t * ps;
                let u_cpu = (ux * cs + uy * sn) * fx;
                let v_cpu = (-ux * sn + uy * cs) * fy;
                let txp_cpu = u_cpu * inv_scale + tw * 0.5;
                let typ_cpu = -(v_cpu / ro) * inv_scale + th * 0.5;

                let txp_gpu = rec.u0 + (lx as f32) * rec.du_dx + (ly as f32) * rec.du_dy;
                let typ_gpu = rec.v0 + (lx as f32) * rec.dv_dx + (ly as f32) * rec.dv_dy;
                assert!(
                    (txp_cpu - txp_gpu).abs() < 1e-4 && (typ_cpu - typ_gpu).abs() < 1e-4,
                    "zoom={zoom} ({lx},{ly}): cpu=({txp_cpu},{typ_cpu}) gpu=({txp_gpu},{typ_gpu})"
                );
            }

            // Also verify round tip affine folding on the exact same zoom/tilt/flip!
            let mut round_brush = brush.clone();
            round_brush.tip = BrushTip::Round;
            let round_assets = prepare_assets(&round_brush).unwrap();
            let PackDabResult::Packed(rrec) = pack_dab_for_gpu(&round_brush, &round_assets, &xf, &dab, false) else {
                panic!("expected round dab to pack at zoom {zoom}");
            };
            assert_eq!(rrec.flags & DAB_FLAG_SAMPLED, 0);
            for &(lx, ly) in &[(0u32, 0u32), (130, 130), (259, 259)] {
                let dx = (dab_off_x + (f64::from(lx) + 0.5 - half_w) * xf.brush_per_phys_x) as f32;
                let dy = (dab_off_y + (f64::from(ly) + 0.5 - half_h) * xf.brush_per_phys_y) as f32;
                let (mut ux, mut uy) = (dx, -dy);
                let t = (ux * pc + uy * ps) * k;
                ux += t * pc;
                uy += t * ps;
                let u_cpu = (ux * cs + uy * sn) * fx * ro;
                let v_cpu = (-ux * sn + uy * cs) * fy;
                let u_gpu = rrec.u0 + (lx as f32) * rrec.du_dx + (ly as f32) * rrec.du_dy;
                let v_gpu = rrec.v0 + (lx as f32) * rrec.dv_dx + (ly as f32) * rrec.dv_dy;
                assert!(
                    (u_cpu - u_gpu).abs() < 1e-4 && (v_cpu - v_gpu).abs() < 1e-4,
                    "round zoom={zoom} ({lx},{ly}): cpu=({u_cpu},{v_cpu}) gpu=({u_gpu},{v_gpu})"
                );
            }
        }
    }

    #[test]
    fn extreme_deep_zoom_above_4096x_and_dab_cap_return_fallback_cpu() {
        let brush = StrokeBrush { authored_size: 40.0, spacing: 0.05, ..Default::default() };
        let stroke = make_stroke(brush, 40.0, vec![[0.0, 0.0], [30.0, 0.0]]);

        // Pick a fine LOD where `phys_per_brush > 4096.0`.
        let anchor_unit = coordinates::local_unit(0).unwrap();
        let mut ultra_fine_lod = 0u8;
        for lod in 0..=MAX_TILE_LOD {
            let pt = pixel_ticks(lod);
            if (anchor_unit as f64 / pt as f64) > 5000.0 {
                ultra_fine_lod = lod;
                break;
            }
        }
        let tile = TileKey { lod: ultra_fine_lod, tx: 0, ty: 0 };
        let outcome = pack_world_stroke_for_gpu_tile_with_dab_cache(&stroke, tile, MAX_GPU_DABS_PER_TILE_DESKTOP, None).unwrap();
        assert!(matches!(outcome, GpuStrokePackOutcome::FallbackCpu), "expected FallbackCpu above 4096x zoom");

        // Tight `max_dabs = 2` triggers FallbackCpu at 1x zoom.
        let tile_1x = tile_at_origin_for_zoom(1.0);
        let capped = pack_world_stroke_for_gpu_tile_with_dab_cache(&stroke, tile_1x, 2, None).unwrap();
        assert!(matches!(capped, GpuStrokePackOutcome::FallbackCpu), "expected FallbackCpu when dabs exceed max_dabs");
    }

    #[test]
    fn i128_le_u32x4_dither_origin_matches_world_layer_dither_noise_across_huge_and_negative_coords() {
        fn add128_u32(w: [u32; 4], add: u32) -> [u32; 4] {
            let (w0, c0) = w[0].overflowing_add(add);
            let (w1, c1) = w[1].overflowing_add(u32::from(c0));
            let (w2, c2) = w[2].overflowing_add(u32::from(c1));
            let w3 = w[3].wrapping_add(u32::from(c2));
            [w0, w1, w2, w3]
        }
        fn words_to_u64_pair(w: [u32; 4]) -> (u64, u64) {
            let lo = u64::from(w[0]) | (u64::from(w[1]) << 32);
            let hi = u64::from(w[2]) | (u64::from(w[3]) << 32);
            (lo, hi)
        }
        let test_tiles = [
            TileKey { lod: 90, tx: 0, ty: 0 },
            TileKey { lod: 50, tx: -1, ty: -1 },
            TileKey { lod: 12, tx: -123_456_789_012_345_678_901, ty: 987_654_321_098_765_432_109 },
            TileKey { lod: 0, tx: -5, ty: -999_999_999_999_999 },
        ];
        for tile in test_tiles {
            let (bx_w, by_w) = tile_dither_world_origin_u32x4(tile);
            let base_wx = tile.tx.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
            let base_wy = tile.ty.wrapping_mul(i128::from(TILE_LOGICAL)).wrapping_sub(i128::from(TILE_APRON));
            for &(lx, ly) in &[(0u32, 0u32), (2, 2), (130, 77), (259, 259)] {
                let wx = base_wx.wrapping_add(i128::from(lx));
                let wy = base_wy.wrapping_add(i128::from(ly));
                let (wx_lo, wx_hi) = words_to_u64_pair(add128_u32(bx_w, lx));
                let (wy_lo, wy_hi) = words_to_u64_pair(add128_u32(by_w, ly));
                assert_eq!(wx_lo, wx as u64);
                assert_eq!(wx_hi, (wx >> 64) as u64);
                assert_eq!(wy_lo, wy as u64);
                assert_eq!(wy_hi, (wy >> 64) as u64);
                for layer in [0u8, 3, 7] {
                    let expected = world_layer_dither_noise(wx, wy, tile.lod, layer);
                    let mut h = wx_lo.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    h ^= wy_lo.wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    h ^= wx_hi.wrapping_mul(0x94D0_49BB_1331_11EB);
                    h ^= wy_hi.wrapping_mul(0xD6E8_FEB8_6659_FD93);
                    h ^= u64::from(tile.lod).wrapping_mul(0x517C_C1B7_2722_0A95) ^ super::super::DITHER_SALT;
                    h ^= u64::from(layer).wrapping_add(1).wrapping_mul(0x2545_F491_4F6C_DD1D);
                    h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    h ^= h >> 31;
                    let actual = ((h >> 40) as f32) * (1.0 / 16_777_216.0);
                    assert_eq!(actual.to_bits(), expected.to_bits());
                }
            }
        }
    }

    #[test]
    fn live_tile_brush_gpu_delta_and_ensure_lod_gpu_avoid_cpu_rebuilds() {
        let all = presets::builtin();
        let filbert = all.iter().find(|p| p.name == "Filbert Paint").unwrap();
        let mut brush = to_stroke_brush(&filbert.brush, 1.0, false).unwrap();
        brush.authored_size = 200.0;
        let tile = tile_at_origin_for_zoom(1.0);
        let far_tile = TileKey { lod: tile.lod, tx: tile.tx + 50, ty: tile.ty + 50 };
        let stroke = make_stroke(brush, 200.0, vec![[0.0, 0.0], [30.0, 0.0]]);
        let mut live = LiveTileBrush::new(&stroke, tile.lod).unwrap();
        assert_eq!(live.lod_epoch(), 0);
        assert_eq!(live.tile_state_count(), 0);

        // Intersecting tile query finds `tile`, skips `far_tile`, and leaves CPU `tile_states` empty.
        let hit = live.intersecting_tiles_gpu(&[tile, far_tile]).unwrap();
        assert_eq!(hit, vec![tile]);
        assert_eq!(live.tile_state_count(), 0);

        let GpuLiveDeltaOutcome::Empty = live.extract_gpu_delta_for_tile(far_tile, 0, 0, MAX_GPU_DABS_PER_TILE_DESKTOP).unwrap() else {
            panic!("far_tile should be Empty");
        };
        let GpuLiveDeltaOutcome::Ready(d1) = live.extract_gpu_delta_for_tile(tile, 0, 0, MAX_GPU_DABS_PER_TILE_DESKTOP).unwrap() else {
            panic!("tile should be Ready");
        };
        assert!(!d1.stroke_params.dabs.is_empty());
        assert_eq!(d1.lod_epoch, 0);
        assert_eq!(live.tile_state_count(), 0);

        // Incremental second pointer point emits ONLY delta dabs.
        live.sync_points(&[[0.0, 0.0], [30.0, 0.0], [60.0, 10.0]], None).unwrap();
        let GpuLiveDeltaOutcome::Ready(d2) =
            live.extract_gpu_delta_for_tile(tile, d1.next_applied_committed, d1.next_applied_duals, MAX_GPU_DABS_PER_TILE_DESKTOP).unwrap()
        else {
            panic!("incremental delta should be Ready");
        };
        assert!(d2.next_applied_committed > d1.next_applied_committed);
        assert!(!d2.stroke_params.dabs.is_empty());

        // No-op frame emits zero new committed dabs while staying Ready because tile already has committed state.
        let GpuLiveDeltaOutcome::Ready(d3) =
            live.extract_gpu_delta_for_tile(tile, d2.next_applied_committed, d2.next_applied_duals, MAX_GPU_DABS_PER_TILE_DESKTOP).unwrap()
        else {
            panic!("already-populated tile must remain Ready on zero-delta frame");
        };
        assert!(d3.stroke_params.dabs.is_empty());

        // `ensure_lod_gpu` bumps `lod_epoch` cleanly without allocating CPU tile states.
        let next_lod = tile.lod.saturating_sub(1);
        live.ensure_lod_gpu(next_lod);
        assert_eq!(live.lod(), next_lod);
        assert_eq!(live.lod_epoch(), 1);
        assert_eq!(live.tile_state_count(), 0);
    }

    #[test]
    fn aliased_round_square_and_sampled_pack_snapped_coords_matching_cpu() {
        let tile = tile_at_origin_for_zoom(1.0);
        let dab = Dab {
            center: photocraft_geom::Point { x: 2.3, y: -1.7 },
            radius: 10.0,
            angle: 0.4,
            roundness: 0.7,
            flip_x: false,
            flip_y: true,
            proj_scale: 1.0,
            proj_angle: 0.0,
            alpha: 1.0,
            opacity: 1.0,
            color: [1.0; 4],
            depth: 1.0,
            index: 0,
            wet: 1.0,
            mix: 1.0,
        };

        // 1. Aliased Square
        let sq_brush = StrokeBrush { authored_size: 20.0, aliased: true, square: true, ..Default::default() };
        let sq_stroke = make_stroke(sq_brush.clone(), 20.0, vec![[0.0, 0.0], [5.0, 5.0]]);
        let xf = BrushTransform::for_world_tile(&sq_stroke, &sq_brush, tile).unwrap().unwrap();
        let assets = prepare_assets(&sq_brush).unwrap();
        let PackDabResult::Packed(rec) = pack_dab_for_gpu(&sq_brush, &assets, &xf, &dab, false) else {
            panic!("expected aliased square dab to pack");
        };
        assert_ne!(rec.flags & (DAB_FLAG_ALIASED | DAB_FLAG_SQUARE), 0);
        assert_eq!(rec.flags & DAB_FLAG_SAMPLED, 0);
        let (gx, gy) = grid_center(dab.center.x, dab.center.y, 2.0 * dab.radius);
        assert!((rec.p1 - (f64::from(gx) - f64::from(gx).floor()) as f32).abs() < 1e-6);
        assert!((rec.p2 - (f64::from(gy) - f64::from(gy).floor()) as f32).abs() < 1e-6);

        // 2. Aliased Round
        let rd_brush = StrokeBrush { authored_size: 20.0, aliased: true, square: false, ..Default::default() };
        let rd_assets = prepare_assets(&rd_brush).unwrap();
        let PackDabResult::Packed(rd_rec) = pack_dab_for_gpu(&rd_brush, &rd_assets, &xf, &dab, false) else {
            panic!("expected aliased round dab to pack");
        };
        assert_ne!(rd_rec.flags & DAB_FLAG_ALIASED, 0);
        assert_eq!(rd_rec.flags & (DAB_FLAG_SQUARE | DAB_FLAG_SAMPLED), 0);
        assert!(rd_rec.inv_rm > 0.0);

        // 3. Aliased Sampled
        let sp_brush = StrokeBrush {
            authored_size: 20.0,
            aliased: true,
            square: false,
            tip: BrushTip::Procedural { style: ProceduralTipStyle::Chalk, size: 64, seed: 7, param: 0 },
            ..Default::default()
        };
        let sp_assets = prepare_assets(&sp_brush).unwrap();
        let PackDabResult::Packed(sp_rec) = pack_dab_for_gpu(&sp_brush, &sp_assets, &xf, &dab, false) else {
            panic!("expected aliased sampled dab to pack");
        };
        assert_eq!(sp_rec.flags & (DAB_FLAG_ALIASED | DAB_FLAG_SAMPLED), DAB_FLAG_ALIASED | DAB_FLAG_SAMPLED);
        assert_eq!(sp_rec.p0, 64.0);
        assert_eq!(sp_rec.p1, 64.0);
    }
}
