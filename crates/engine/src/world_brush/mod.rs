//! Single-source-of-truth multi-scale brush converter and viewport-clipped rasterizer
//! for shared canvases (`World`).
//!
//! Both CPU exports/thumbnails (`world_media::WorldRenderer`) and the native GPU
//! compositor (`komaphone_world_gpu::WorldGpu`) rasterize `StrokeBrush` strokes through
//! this module, guaranteeing pixel-identical opacity, flow, overlap, tip shape, dynamics,
//! texture, dual brush, wet edges, smoothing, and deep-zoom behavior across live previews,
//! peer previews, accepted art, reopen, catch-up playback, tours, PNG exports, and thumbnails.

use crate::EngineError;
use photocraft_scene::Double;

mod convert;
#[cfg(test)]
#[path = "tests.rs"]
mod cp2_tests;
mod dab_cache;
mod live;
mod rasterize;

pub use convert::{blend_mode_from_paint, blend_mode_to_paint, to_color_blend_mode, to_paint_settings, to_stroke_brush, validate_stroke_brush_assets};
pub use dab_cache::{
    CachedStrokeDabs, DAB_CHUNK, STROKE_DAB_CACHE_MAX_BYTES, STROKE_DAB_CACHE_MAX_ENTRIES, STROKE_DAB_CACHE_MIN_DABS, STROKE_DAB_CACHE_MIN_POINTS,
    StrokeDabCache, StrokeDabCacheKey, StrokeDabCacheStats, clear_stroke_dab_cache, global_stroke_dab_cache, stroke_dab_cache_stats,
};
pub use live::{LiveTileBrush, LiveWorldBrush};
pub use rasterize::{
    BrushTile, RasterizedBrushStroke, composite_brush_onto_layer, composite_brush_onto_layer_rgba8_tile, composite_brush_onto_rgba8_tile,
    pack_world_layer_tile_rgba8, pack_world_tile_rgba8, rasterize_world_stroke, rasterize_world_stroke_in_tile, rasterize_world_stroke_in_tile_with_dab_cache,
    rasterize_world_stroke_overview, rasterize_world_stroke_with_dab_cache, stroke_points_in_brush_space, world_layer_dither_noise,
};

/// Edge of one viewport brush tile in physical pixels. `64 * 4 = 256` bytes per row,
/// matching `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` with zero padding overhead.
pub const WORLD_BRUSH_TILE: u32 = 64;

/// Maximum combined primary + dual dabs rasterized for a single shared-canvas stroke.
pub const MAX_STROKE_DABS: usize = 32_768;

/// Default per-render work budget (physical pixel samples).
pub const MAX_BRUSH_WORK_SAMPLES: u64 = 268_435_456;

pub(super) const DITHER_SALT: u64 = 0x0000_6469_7468_6572;
pub(super) const NOISE_SALT: u64 = 0x006E_6F69_7365;
pub(super) const SMALL_TIP_RADIUS: f32 = 3.0;
pub(super) const SUBPIXEL: [f64; 4] = [-0.375, -0.125, 0.125, 0.375];
pub(super) const TIP_EDGE_PX: f32 = 1.2;
pub(super) const TIP_SHAPE: [(f32, f32); 11] =
    [(0.00, 0.664), (0.14, 0.58), (0.28, 0.50), (0.40, 0.44), (0.52, 0.36), (0.63, 0.29), (0.70, 0.24), (0.78, 0.19), (0.84, 0.15), (0.89, 0.11), (1.00, 0.0)];

pub(super) fn err(msg: impl Into<String>) -> EngineError {
    EngineError::Other(msg.into())
}

// ---------------------------------------------------------------------------
// 106-bit Double pattern wrapping helpers (uses photocraft_scene::Double)
// ---------------------------------------------------------------------------

pub(super) trait DoubleExt {
    fn rem_euclid_period(self, period: Self) -> f64;
    fn wrap_i32_cell(self) -> (i32, f64);
}

impl DoubleExt for Double {
    /// Exact 106-bit Euclidean remainder modulo a positive `period`, preserving
    /// arbitrary pattern tiling periods across all 12 deep-zoom depths.
    fn rem_euclid_period(self, period: Self) -> f64 {
        let p = period.value();
        if !p.is_finite() || p <= 0.0 {
            return 0.0;
        }
        let q_d = self.div(period);
        let q_hi = q_d.hi.floor();
        let rem1 = self.sub(period.mul(Self::scalar(q_hi)));
        let q_lo = rem1.div(period).value().floor();
        let mut r = rem1.sub(period.mul(Self::scalar(q_lo))).value();
        if r < 0.0 {
            r += p;
        }
        if r >= p {
            r -= p;
        }
        if r.is_finite() { r.clamp(0.0, p) } else { 0.0 }
    }
    /// Split into an `i32`-wrapped integer grid cell and fractional offset in `[0, 1)`.
    /// Bit-identical to `(x.floor() as i32, x - x.floor())` across the entire `i32` range,
    /// while preventing `as i32` saturation collapse at deep ancestor zoom.
    fn wrap_i32_cell(self) -> (i32, f64) {
        const TWO_POW_32: f64 = 4_294_967_296.0;
        let r = self.rem_euclid_period(Self::scalar(TWO_POW_32));
        let fl = r.floor();
        let cell = (fl as u32) as i32;
        (cell, r - fl)
    }
}
