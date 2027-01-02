//! WebGPU-clean WGSL compute kernels, POD upload structs, tile scratch pool, and dispatch helpers
//! for Shared Canvas Run 3 (`TRL-09-B` GPU Brush Rasterization + `PERF-09B` Live Brush Engine).
//!
//! All 7 compute kernels use `@workgroup_size(8, 8, 1)` over storage buffers (zero storage
//! textures, `<= 6` storage buffers per stage) with strict uniform control flow for all
//! `workgroupBarrier()` calls and exact chronological 32-dab shared-memory bitmask culling.

// Wired into `WorldGpu` by `run3-integ` (`brush_baker.rs` / `brush_live.rs`).
#![allow(dead_code)]

use std::sync::OnceLock;

use eframe::wgpu;
use photocraft_color::BlendMode as ColorBlendMode;
use photocraft_engine::scene::brush::{BrushBlendMode, BrushMaskMode};
use photocraft_engine::scene::spatial::TILE_PHYSICAL;
use photocraft_paint::MaskMode as PaintMaskMode;

use super::Result;
use super::brush_assets::GpuBrushAssetPool;

/// Physical tile edge length (`260 px` = `256` logical + `2 px` apron on each side).
pub(crate) const TILE_SIDE: u32 = TILE_PHYSICAL;
/// Total pixels in one `260×260` physical tile (`67_600`).
pub(crate) const TILE_PIXELS: u32 = TILE_SIDE * TILE_SIDE;
/// Row stride in `u32` words for aligned RGBA8 tile output (`320 * 4 = 1280 B`, 256-byte aligned).
pub(crate) const ALIGNED_ROW_U32S: u32 = 320;
/// Total `u32` words per aligned RGBA8 tile slot (`260 * 320 = 83_200` u32s = `332_800 B`).
pub(crate) const ALIGNED_TILE_RGBA8_U32S: u32 = TILE_SIDE * ALIGNED_ROW_U32S;
/// Total `u32` words per `Rgba16Unorm` checkpoint slot (`260 * 260 * 2 = 135_200` u32s = `540_800 B`).
pub(crate) const TILE_RGBA16_U32S: u32 = TILE_PIXELS * 2;
/// Compute workgroup edge (`8×8 = 64` threads).
pub(crate) const WORKGROUP_SIZE: u32 = 8;
/// Workgroups along each axis to cover `260×260` (`ceil(260 / 8) = 33`).
pub(crate) const TILE_DISPATCH_GROUPS: u32 = TILE_SIDE.div_ceil(WORKGROUP_SIZE);

/// Default scratch pool tile slots in desktop vs conservative modes.
pub(crate) const SCRATCH_SLOTS_DESKTOP: u32 = 8;
pub(crate) const SCRATCH_SLOTS_CONSERVATIVE: u32 = 2;
pub(crate) const RGBA16_SLOTS_DESKTOP: u32 = 2;
pub(crate) const RGBA16_SLOTS_CONSERVATIVE: u32 = 1;

/// Sentinel index meaning "no asset / skip optional output / no prior live accum slot".
pub(crate) const GPU_NONE_INDEX: u32 = u32::MAX;

// ---------------------------------------------------------------------------
// Bitflags & Enum Mappings (1:1 with `crates/scene/src/brush.rs` & `gpu_pack.rs`)
// ---------------------------------------------------------------------------

pub(crate) const DAB_FLAG_DUAL: u32 = 1 << 0;
pub(crate) const DAB_FLAG_SAMPLED: u32 = 1 << 1;
pub(crate) const DAB_FLAG_ALIASED: u32 = 1 << 2;
pub(crate) const DAB_FLAG_SQUARE: u32 = 1 << 3;
pub(crate) const DAB_FLAG_SMALL_SSAA: u32 = 1 << 4;
pub(crate) const DAB_FLAG_WET: u32 = 1 << 5;
pub(crate) const DAB_FLAG_NOISE: u32 = 1 << 6;
pub(crate) const DAB_FLAG_TEX_TIP: u32 = 1 << 7;
pub(crate) const DAB_FLAG_ALIASED_SSAA: u32 = 1 << 8;

pub(crate) const STROKE_FLAG_ERASE: u32 = 1 << 0;
pub(crate) const STROKE_FLAG_BEHIND: u32 = 1 << 1;
pub(crate) const STROKE_FLAG_PRESERVE_ALPHA: u32 = 1 << 2;
pub(crate) const STROKE_FLAG_WET_EDGES: u32 = 1 << 3;
pub(crate) const STROKE_FLAG_HAS_DUAL: u32 = 1 << 4;
pub(crate) const STROKE_FLAG_HAS_STROKE_TEX: u32 = 1 << 5;
pub(crate) const STROKE_FLAG_PER_DAB_COLOR: u32 = 1 << 6;
pub(crate) const STROKE_FLAG_DISSOLVE: u32 = 1 << 7;
pub(crate) const STROKE_FLAG_ALIASED: u32 = 1 << 8;
pub(crate) const STROKE_FLAG_LIVE_ACCUM_ONLY: u32 = 1 << 9;

pub(crate) const CAPSULE_FLAG_ERASE: u32 = 1 << 0;
pub(crate) const CAPSULE_FLAG_PRESERVE_ALPHA: u32 = 1 << 1;

pub(crate) const RECT_KIND_FILL: u32 = 0;
pub(crate) const RECT_KIND_BLEND: u32 = 1;
pub(crate) const RECT_KIND_MEDIA_NEAREST: u32 = 2;
/// Alias matching `GpuTileItem::RectRgbaOver` (`RECT_FLAG_PREMUL_SRC` / `RECT_FLAG_BILINEAR_SRC`).
pub(crate) const RECT_KIND_RGBA_OVER: u32 = RECT_KIND_MEDIA_NEAREST;
pub(crate) const RECT_KIND_SUMMARY_BOX: u32 = 3;
pub(crate) const RECT_FLAG_PRESERVE_ALPHA: u32 = 1 << 0;
pub(crate) const RECT_FLAG_PREMUL_SRC: u32 = 1 << 1;
pub(crate) const RECT_FLAG_BILINEAR_SRC: u32 = 1 << 2;

pub(crate) const CLEAR_MODE_ZERO: u32 = 0;
pub(crate) const CLEAR_MODE_UNPACK_RGBA16: u32 = 1;

pub(crate) const LIVE_BASE_EMPTY: u32 = 0;
pub(crate) const LIVE_BASE_EXACT_SLOT: u32 = 1;
pub(crate) const LIVE_BASE_COARSE_BILINEAR: u32 = 2;
pub(crate) const LIVE_BASE_COARSE_NEAREST: u32 = 3;

/// Map `BrushBlendMode` (`0..=32`) to its WGSL blend mode code (exact variant order in `brush.rs`).
#[inline]
pub(crate) const fn brush_blend_mode_to_u32(mode: BrushBlendMode) -> u32 {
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

/// Map `photocraft_color::BlendMode` to its WGSL blend mode code (`PassThrough` maps to `Normal = 0`).
#[inline]
pub(crate) const fn color_blend_mode_to_u32(mode: ColorBlendMode) -> u32 {
    match mode {
        ColorBlendMode::PassThrough | ColorBlendMode::Normal => 0,
        ColorBlendMode::Dissolve => 1,
        ColorBlendMode::Darken => 2,
        ColorBlendMode::Multiply => 3,
        ColorBlendMode::ColorBurn => 4,
        ColorBlendMode::LinearBurn => 5,
        ColorBlendMode::DarkerColor => 6,
        ColorBlendMode::Lighten => 7,
        ColorBlendMode::Screen => 8,
        ColorBlendMode::ColorDodge => 9,
        ColorBlendMode::LinearDodge => 10,
        ColorBlendMode::LighterColor => 11,
        ColorBlendMode::Overlay => 12,
        ColorBlendMode::SoftLight => 13,
        ColorBlendMode::HardLight => 14,
        ColorBlendMode::VividLight => 15,
        ColorBlendMode::LinearLight => 16,
        ColorBlendMode::PinLight => 17,
        ColorBlendMode::HardMix => 18,
        ColorBlendMode::Difference => 19,
        ColorBlendMode::Exclusion => 20,
        ColorBlendMode::Subtract => 21,
        ColorBlendMode::Divide => 22,
        ColorBlendMode::Hue => 23,
        ColorBlendMode::Saturation => 24,
        ColorBlendMode::Color => 25,
        ColorBlendMode::Luminosity => 26,
        ColorBlendMode::Reflect => 27,
        ColorBlendMode::Glow => 28,
        ColorBlendMode::Negation => 29,
        ColorBlendMode::Xor => 30,
        ColorBlendMode::PaintNetColorBurn => 31,
        ColorBlendMode::PaintNetColorDodge => 32,
    }
}

/// Map `BrushMaskMode` (`0..=9`) to its WGSL mask/texture combine code.
#[inline]
pub(crate) const fn brush_mask_mode_to_u32(mode: BrushMaskMode) -> u32 {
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

/// Map `photocraft_paint::MaskMode` (`0..=9`) to its WGSL mask/texture combine code.
#[inline]
pub(crate) const fn paint_mask_mode_to_u32(mode: PaintMaskMode) -> u32 {
    match mode {
        PaintMaskMode::Multiply => 0,
        PaintMaskMode::Subtract => 1,
        PaintMaskMode::Darken => 2,
        PaintMaskMode::Overlay => 3,
        PaintMaskMode::ColorDodge => 4,
        PaintMaskMode::ColorBurn => 5,
        PaintMaskMode::LinearBurn => 6,
        PaintMaskMode::HardMix => 7,
        PaintMaskMode::LinearHeight => 8,
        PaintMaskMode::Height => 9,
    }
}

/// Split a signed 128-bit world pixel coordinate into 4 little-endian `u32` words for WGSL.
#[inline]
pub(crate) const fn i128_to_u32x4(v: i128) -> [u32; 4] {
    let b = v.to_le_bytes();
    [
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
    ]
}

/// Pack `aliased`, `lod`, and `layer` into the `flags_lod_layer` word used by pack/live kernels.
#[inline]
pub(crate) const fn pack_flags_lod_layer(aliased: bool, lod: u8, layer: u8) -> u32 {
    (aliased as u32) | ((lod as u32) << 8) | ((layer as u32) << 16)
}

// ---------------------------------------------------------------------------
// Safe-Rust GPU POD Upload Structs (zero unsafe, zero bytemuck dependency)
// ---------------------------------------------------------------------------

/// Byte size of one WGSL `GpuDab` (`96 B` = `6 x vec4`).
pub(crate) const GPU_DAB_BYTES: usize = 96;

/// Per-dab record matching WGSL `struct GpuDab` (`96 B`, 16-byte aligned).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuDab {
    pub x0_x1: u32,
    pub y0_y1: u32,
    pub flags: u32,
    pub tip_meta_idx: u32,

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

impl GpuDab {
    #[inline]
    pub(crate) fn pack_bounds(x0: u16, x1: u16, y0: u16, y1: u16) -> (u32, u32) {
        (u32::from(x0) | (u32::from(x1) << 16), u32::from(y0) | (u32::from(y1) << 16))
    }

    pub(crate) fn write_le_bytes(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.x0_x1.to_le_bytes());
        out.extend_from_slice(&self.y0_y1.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.tip_meta_idx.to_le_bytes());

        out.extend_from_slice(&self.u0.to_le_bytes());
        out.extend_from_slice(&self.v0.to_le_bytes());
        out.extend_from_slice(&self.du_dx.to_le_bytes());
        out.extend_from_slice(&self.dv_dx.to_le_bytes());

        out.extend_from_slice(&self.du_dy.to_le_bytes());
        out.extend_from_slice(&self.dv_dy.to_le_bytes());
        out.extend_from_slice(&self.alpha.to_le_bytes());
        out.extend_from_slice(&self.opacity.to_le_bytes());

        out.extend_from_slice(&self.p0.to_le_bytes());
        out.extend_from_slice(&self.p1.to_le_bytes());
        out.extend_from_slice(&self.p2.to_le_bytes());
        out.extend_from_slice(&self.p3.to_le_bytes());

        for c in self.color {
            out.extend_from_slice(&c.to_le_bytes());
        }

        out.extend_from_slice(&self.depth_param.to_le_bytes());
        out.extend_from_slice(&self.inv_rm.to_le_bytes());
        out.extend_from_slice(&self.aux0.to_le_bytes());
        out.extend_from_slice(&self.aux1.to_le_bytes());
    }
}

/// Byte size of WGSL `GpuStrokeParams` (`112 B` = `7 x vec4`).
pub(crate) const GPU_STROKE_PARAMS_BYTES: usize = 112;

/// Per-stroke-on-tile uniform matching WGSL `struct GpuStrokeParams` (`128 B`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuStrokeParams {
    pub tile_slot: u32,
    pub dab_start: u32,
    pub dab_count: u32,
    pub flags: u32,

    pub blend_mode: u32,
    pub dual_mode: u32,
    pub tex_mode: u32,
    pub tex_meta_idx: u32,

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
}

impl GpuStrokeParams {
    pub(crate) fn to_le_bytes(self) -> [u8; GPU_STROKE_PARAMS_BYTES] {
        let mut out = [0u8; GPU_STROKE_PARAMS_BYTES];
        let mut pos = 0usize;
        let mut push = |b: [u8; 4]| {
            if let Some(dst) = out.get_mut(pos..pos + 4) {
                dst.copy_from_slice(&b);
            }
            pos += 4;
        };
        push(self.tile_slot.to_le_bytes());
        push(self.dab_start.to_le_bytes());
        push(self.dab_count.to_le_bytes());
        push(self.flags.to_le_bytes());

        push(self.blend_mode.to_le_bytes());
        push(self.dual_mode.to_le_bytes());
        push(self.tex_mode.to_le_bytes());
        push(self.tex_meta_idx.to_le_bytes());

        for c in self.color {
            push(c.to_le_bytes());
        }

        push(self.opacity.to_le_bytes());
        push(self.tex_depth.to_le_bytes());
        push(self.dbx.to_le_bytes());
        push(self.dby.to_le_bytes());

        push(self.tex_origin_x.to_le_bytes());
        push(self.tex_origin_y.to_le_bytes());
        push(self.tex_step_x.to_le_bytes());
        push(self.tex_step_y.to_le_bytes());

        push(self.hx0.to_le_bytes());
        push(self.hy0.to_le_bytes());
        push(self.fx0.to_le_bytes());
        push(self.fy0.to_le_bytes());

        push(self.seed_lo.to_le_bytes());
        push(self.seed_hi.to_le_bytes());
        push(self.tile_bx0.to_le_bytes());
        push(self.tile_by0.to_le_bytes());
        out
    }
}

/// Byte size of WGSL `GpuClearUnpackParams` (`16 B`).
pub(crate) const GPU_CLEAR_UNPACK_BYTES: usize = 16;

/// Uniform parameters for `cs_clear_or_unpack_tile` (`16 B`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GpuClearUnpackParams {
    pub tile_slot: u32,
    pub mode: u32,
    pub src_u32_offset: u32,
    pub _pad: u32,
}

impl GpuClearUnpackParams {
    pub(crate) fn to_le_bytes(self) -> [u8; GPU_CLEAR_UNPACK_BYTES] {
        let mut out = [0u8; GPU_CLEAR_UNPACK_BYTES];
        out[0..4].copy_from_slice(&self.tile_slot.to_le_bytes());
        out[4..8].copy_from_slice(&self.mode.to_le_bytes());
        out[8..12].copy_from_slice(&self.src_u32_offset.to_le_bytes());
        out[12..16].copy_from_slice(&self._pad.to_le_bytes());
        out
    }
}

/// Byte size of WGSL `GpuCapsuleParams` (`48 B`).
pub(crate) const GPU_CAPSULE_PARAMS_BYTES: usize = 48;

/// Uniform parameters for `cs_raster_legacy_capsule` (`48 B`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuCapsuleParams {
    pub tile_slot: u32,
    pub pt_start: u32,
    pub pt_count: u32,
    pub flags: u32,
    pub outer: f32,
    pub sub_scale: f32,
    pub _pad0: u32,
    pub _pad1: u32,
    pub color: [f32; 4],
}

impl GpuCapsuleParams {
    pub(crate) fn to_le_bytes(self) -> [u8; GPU_CAPSULE_PARAMS_BYTES] {
        let mut out = [0u8; GPU_CAPSULE_PARAMS_BYTES];
        out[0..4].copy_from_slice(&self.tile_slot.to_le_bytes());
        out[4..8].copy_from_slice(&self.pt_start.to_le_bytes());
        out[8..12].copy_from_slice(&self.pt_count.to_le_bytes());
        out[12..16].copy_from_slice(&self.flags.to_le_bytes());
        out[16..20].copy_from_slice(&self.outer.to_le_bytes());
        out[20..24].copy_from_slice(&self.sub_scale.to_le_bytes());
        out[24..28].copy_from_slice(&self._pad0.to_le_bytes());
        out[28..32].copy_from_slice(&self._pad1.to_le_bytes());
        for (i, c) in self.color.iter().enumerate() {
            let off = 32 + i * 4;
            if let Some(dst) = out.get_mut(off..off + 4) {
                dst.copy_from_slice(&c.to_le_bytes());
            }
        }
        out
    }
}

/// Byte size of WGSL `GpuRectItemParams` (`80 B`).
pub(crate) const GPU_RECT_ITEM_PARAMS_BYTES: usize = 80;

/// Uniform parameters for `cs_composite_rect_item` (`80 B`).
///
/// - `RECT_KIND_FILL`: `mask_byte_offset` indexes `Gray8` mask bytes in `rect_bytes`.
/// - `RECT_KIND_BLEND`: `rgba_byte_offset` indexes premul `Rgba8` bytes, `mask_byte_offset` indexes `Gray8`.
/// - `RECT_KIND_MEDIA_NEAREST`: `rgba_byte_offset` indexes straight `Rgba8` bytes.
/// - `RECT_KIND_SUMMARY_BOX`: `src_w` is subcell count, `rgba_byte_offset` is byte offset (multiple of 4)
///   to `src_w * 8` little-endian `f32`s `[sx0, sy0, sx1, sy1, r, g, b, a]`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuRectItemParams {
    pub tile_slot: u32,
    pub kind: u32,
    pub flags: u32,
    pub src_w: u32,

    pub src_h: u32,
    pub rgba_byte_offset: u32,
    pub mask_byte_offset: u32,
    pub _pad: u32,

    pub start_x: f32,
    pub start_y: f32,
    pub size_x: f32,
    pub size_y: f32,

    /// Inclusive-exclusive tile pixel bounds `[x0, y0, x1, y1]`.
    pub bounds: [u32; 4],
    /// Straight RGBA fill color for `RECT_KIND_FILL`.
    pub color: [f32; 4],
}

impl GpuRectItemParams {
    pub(crate) fn to_le_bytes(self) -> [u8; GPU_RECT_ITEM_PARAMS_BYTES] {
        let mut out = [0u8; GPU_RECT_ITEM_PARAMS_BYTES];
        let mut pos = 0usize;
        let mut push = |b: [u8; 4]| {
            if let Some(dst) = out.get_mut(pos..pos + 4) {
                dst.copy_from_slice(&b);
            }
            pos += 4;
        };
        push(self.tile_slot.to_le_bytes());
        push(self.kind.to_le_bytes());
        push(self.flags.to_le_bytes());
        push(self.src_w.to_le_bytes());

        push(self.src_h.to_le_bytes());
        push(self.rgba_byte_offset.to_le_bytes());
        push(self.mask_byte_offset.to_le_bytes());
        push(self._pad.to_le_bytes());

        push(self.start_x.to_le_bytes());
        push(self.start_y.to_le_bytes());
        push(self.size_x.to_le_bytes());
        push(self.size_y.to_le_bytes());

        for v in self.bounds {
            push(v.to_le_bytes());
        }
        for c in self.color {
            push(c.to_le_bytes());
        }
        out
    }
}

/// Byte size of WGSL `GpuTilePackParams` (`64 B`).
pub(crate) const GPU_TILE_PACK_PARAMS_BYTES: usize = 64;

/// Uniform parameters for `cs_pack_layer_tile` (`64 B`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GpuTilePackParams {
    pub tile_slot: u32,
    /// Aligned RGBA8 slot index (`GPU_NONE_INDEX` to skip RGBA8 write).
    pub out_rgba8_slot: u32,
    /// `Rgba16Unorm` checkpoint slot index (`GPU_NONE_INDEX` to skip checkpoint pack).
    pub out_rgba16_slot: u32,
    /// Bit 0: `aliased`, bits 8..15: `lod`, bits 16..23: `layer`.
    pub flags_lod_layer: u32,
    pub base_wx: [u32; 4],
    pub base_wy: [u32; 4],
    pub nonempty_flag_idx: u32,
    pub _pad: [u32; 3],
}

impl GpuTilePackParams {
    pub(crate) fn to_le_bytes(self) -> [u8; GPU_TILE_PACK_PARAMS_BYTES] {
        let mut out = [0u8; GPU_TILE_PACK_PARAMS_BYTES];
        let mut pos = 0usize;
        let mut push = |b: [u8; 4]| {
            if let Some(dst) = out.get_mut(pos..pos + 4) {
                dst.copy_from_slice(&b);
            }
            pos += 4;
        };
        push(self.tile_slot.to_le_bytes());
        push(self.out_rgba8_slot.to_le_bytes());
        push(self.out_rgba16_slot.to_le_bytes());
        push(self.flags_lod_layer.to_le_bytes());
        for w in self.base_wx {
            push(w.to_le_bytes());
        }
        for w in self.base_wy {
            push(w.to_le_bytes());
        }
        push(self.nonempty_flag_idx.to_le_bytes());
        for p in self._pad {
            push(p.to_le_bytes());
        }
        out
    }
}

/// Byte size of WGSL `GpuLiveCompositeParams` (`80 B`).
pub(crate) const GPU_LIVE_COMPOSITE_PARAMS_BYTES: usize = 80;

/// Uniform parameters for `cs_live_finalize_and_composite` (`80 B`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct GpuLiveCompositeParams {
    /// `LIVE_BASE_EMPTY`, `LIVE_BASE_EXACT_SLOT`, `LIVE_BASE_COARSE_BILINEAR`, or `LIVE_BASE_COARSE_NEAREST`.
    pub base_mode: u32,
    pub base_slice: u32,
    pub base_origin_x: u32,
    pub base_origin_y: u32,

    /// Ancestor tile-local pixel sub-rect `[u0, v0, u1, v1]` in `[0.0 .. 260.0]` for coarse base modes.
    pub base_sub_px: [f32; 4],

    /// Live accum pool slot (`GPU_NONE_INDEX` when stroke has only ephemeral tail dabs).
    pub live_accum_slot: u32,
    /// Output aligned RGBA8 slot in `packed_rgba8`.
    pub out_rgba8_slot: u32,
    /// Bit 0: `aliased`, bits 8..15: `lod`, bits 16..23: `layer`.
    pub flags_lod_layer: u32,
    pub _pad: u32,

    pub base_wx: [u32; 4],
    pub base_wy: [u32; 4],
}

impl GpuLiveCompositeParams {
    pub(crate) fn to_le_bytes(self) -> [u8; GPU_LIVE_COMPOSITE_PARAMS_BYTES] {
        let mut out = [0u8; GPU_LIVE_COMPOSITE_PARAMS_BYTES];
        let mut pos = 0usize;
        let mut push = |b: [u8; 4]| {
            if let Some(dst) = out.get_mut(pos..pos + 4) {
                dst.copy_from_slice(&b);
            }
            pos += 4;
        };
        push(self.base_mode.to_le_bytes());
        push(self.base_slice.to_le_bytes());
        push(self.base_origin_x.to_le_bytes());
        push(self.base_origin_y.to_le_bytes());
        for v in self.base_sub_px {
            push(v.to_le_bytes());
        }
        push(self.live_accum_slot.to_le_bytes());
        push(self.out_rgba8_slot.to_le_bytes());
        push(self.flags_lod_layer.to_le_bytes());
        push(self._pad.to_le_bytes());
        for w in self.base_wx {
            push(w.to_le_bytes());
        }
        for w in self.base_wy {
            push(w.to_le_bytes());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Runtime Capability Detection & Scratch Pool
// ---------------------------------------------------------------------------

/// Returns `true` when `stroke` requires the lazily-compiled extended 31-mode blend kernel
/// rather than the fast common-case (`Normal` / `Dissolve` / `Erase` / `Behind` + `preserve_alpha`) kernel.
#[inline]
pub(crate) const fn stroke_needs_extended_blend(stroke: &GpuStrokeParams) -> bool {
    let is_erase = (stroke.flags & STROKE_FLAG_ERASE) != 0;
    let is_behind = (stroke.flags & STROKE_FLAG_BEHIND) != 0;
    !is_erase && !is_behind && stroke.blend_mode != 0 && stroke.blend_mode != 1
}

/// Compute capability check gating the Run 3 GPU brush pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GpuBrushCapabilities {
    pub supported: bool,
    pub max_storage_binding: u32,
    pub max_workgroup_storage: u32,
    pub max_storage_buffers_per_stage: u32,
    pub max_compute_workgroups: u32,
}

impl GpuBrushCapabilities {
    /// Inspect adapter info and `device.limits()` to verify hardware WebGPU compute support
    /// without storage textures. Software adapters (`wgpu::DeviceType::Cpu`, e.g. Windows WARP
    /// and Mesa llvmpipe) are explicitly gated off so they use the fast native multi-threaded CPU
    /// rasterizer instead of compiling/emulating WGSL brush compute shaders on CPU.
    pub(crate) fn detect(device: &wgpu::Device, adapter_info: &wgpu::AdapterInfo) -> Self {
        Self::detect_from_limits(&device.limits(), adapter_info.device_type)
    }

    pub(crate) fn detect_from_limits(limits: &wgpu::Limits, device_type: wgpu::DeviceType) -> Self {
        let max_storage_binding = limits.max_storage_buffer_binding_size.min(u64::from(u32::MAX)) as u32;
        let max_workgroup_storage = limits.max_compute_workgroup_storage_size;
        let max_storage_buffers_per_stage = limits.max_storage_buffers_per_shader_stage;
        let max_compute_workgroups = limits.max_compute_workgroups_per_dimension;

        let supported = device_type != wgpu::DeviceType::Cpu
            && max_compute_workgroups >= 64
            && max_storage_buffers_per_stage >= 6
            && max_workgroup_storage >= 16_384
            && max_storage_binding >= 16 * 1024 * 1024
            && limits.max_compute_invocations_per_workgroup >= 64
            && limits.max_compute_workgroup_size_x >= WORKGROUP_SIZE
            && limits.max_compute_workgroup_size_y >= WORKGROUP_SIZE;

        Self { supported, max_storage_binding, max_workgroup_storage, max_storage_buffers_per_stage, max_compute_workgroups }
    }
}

/// Reusable GPU scratch buffers for baking static tiles and packing `Rgba8Unorm` / `Rgba16Unorm`.
pub(crate) struct GpuTileScratchPool {
    slot_count: u32,
    rgba16_slots: u32,
    pub(crate) layer_scratch: wgpu::Buffer,
    pub(crate) packed_rgba8: wgpu::Buffer,
    pub(crate) packed_rgba16: wgpu::Buffer,
    pub(crate) nonempty_flags: wgpu::Buffer,
    pub(crate) dummy_storage: wgpu::Buffer,
}

impl GpuTileScratchPool {
    pub(crate) fn new(device: &wgpu::Device, conservative: bool) -> Self {
        let tile_slots = if conservative { SCRATCH_SLOTS_CONSERVATIVE } else { SCRATCH_SLOTS_DESKTOP };
        let rgba16_slots = if conservative { RGBA16_SLOTS_CONSERVATIVE } else { RGBA16_SLOTS_DESKTOP };
        Self::new_with_slots(device, tile_slots, rgba16_slots)
    }

    pub(crate) fn new_with_slots(device: &wgpu::Device, tile_slots: u32, rgba16_slots: u32) -> Self {
        let slot_count = tile_slots.max(1);
        let rgba16_slots = rgba16_slots.max(1);

        let scratch_bytes = u64::from(slot_count).saturating_mul(u64::from(TILE_PIXELS)).saturating_mul(16);
        let rgba8_bytes = u64::from(slot_count).saturating_mul(u64::from(ALIGNED_TILE_RGBA8_U32S)).saturating_mul(4);
        let rgba16_bytes = u64::from(rgba16_slots).saturating_mul(u64::from(TILE_RGBA16_U32S)).saturating_mul(4);
        let flags_bytes = u64::from(slot_count).saturating_mul(4).max(16);

        let layer_scratch = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush f32 tile scratch pool"),
            size: scratch_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let packed_rgba8 = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush packed rgba8 output"),
            size: rgba8_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let packed_rgba16 = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush packed rgba16 checkpoint"),
            size: rgba16_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let nonempty_flags = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush nonempty flags"),
            size: flags_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let dummy_storage = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("world brush dummy storage"),
            size: 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Self { slot_count, rgba16_slots, layer_scratch, packed_rgba8, packed_rgba16, nonempty_flags, dummy_storage }
    }

    pub(crate) fn slot_count(&self) -> u32 {
        self.slot_count
    }

    pub(crate) fn rgba16_slot_count(&self) -> u32 {
        self.rgba16_slots
    }

    #[inline]
    pub(crate) fn rgba8_slot_byte_offset(&self, slot: u32) -> u64 {
        u64::from(slot).saturating_mul(u64::from(ALIGNED_TILE_RGBA8_U32S)).saturating_mul(4)
    }

    #[inline]
    pub(crate) fn rgba16_slot_byte_offset(&self, slot: u32) -> u64 {
        u64::from(slot).saturating_mul(u64::from(TILE_RGBA16_U32S)).saturating_mul(4)
    }

    pub(crate) fn vram_bytes(&self) -> u64 {
        self.layer_scratch
            .size()
            .saturating_add(self.packed_rgba8.size())
            .saturating_add(self.packed_rgba16.size())
            .saturating_add(self.nonempty_flags.size())
            .saturating_add(self.dummy_storage.size())
    }
}

// ---------------------------------------------------------------------------
// Compiled Compute Pipelines & Ergonomic Dispatch Helpers
// ---------------------------------------------------------------------------

/// Lazily compiled Run 3 GPU brush compute pipelines and their explicit bind-group layouts.
///
/// Pipelines compile on first dispatch (`OnceLock`) rather than synchronously inside
/// `WorldGpu::new`, and stroke/live compositing splits into a lean fast-path pipeline
/// (`Normal`/`Dissolve`/`Erase`/`Behind` + `preserve_alpha`, zero 33-mode blend switch) plus a
/// lazily-compiled extended-blend pipeline (compiled only when a stroke actually uses one of the
/// other 31 `BrushBlendMode`s), eliminating multi-second DX12 FXC startup stalls.
pub(crate) struct GpuBrushPipelines {
    uniform_align: u32,
    pub(crate) clear_unpack_layout: wgpu::BindGroupLayout,
    pub(crate) stroke_assets_scratch_layout: wgpu::BindGroupLayout,
    pub(crate) stroke_batch_layout: wgpu::BindGroupLayout,
    pub(crate) capsule_layout: wgpu::BindGroupLayout,
    pub(crate) rect_item_layout: wgpu::BindGroupLayout,
    pub(crate) pack_tile_layout: wgpu::BindGroupLayout,
    pub(crate) live_stamp_assets_layout: wgpu::BindGroupLayout,
    pub(crate) live_finalize_assets_layout: wgpu::BindGroupLayout,
    pub(crate) live_finalize_batch_layout: wgpu::BindGroupLayout,

    clear_or_unpack: OnceLock<wgpu::ComputePipeline>,
    raster_stroke_fast: OnceLock<wgpu::ComputePipeline>,
    raster_stroke_blend: OnceLock<wgpu::ComputePipeline>,
    raster_capsule: OnceLock<wgpu::ComputePipeline>,
    composite_rect: OnceLock<wgpu::ComputePipeline>,
    pack_tile: OnceLock<wgpu::ComputePipeline>,
    live_stamp_committed: OnceLock<wgpu::ComputePipeline>,
    live_finalize_fast: OnceLock<wgpu::ComputePipeline>,
    live_finalize_blend: OnceLock<wgpu::ComputePipeline>,
}

impl GpuBrushPipelines {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        let uniform_align = device.limits().min_uniform_buffer_offset_alignment.max(256);

        let clear_unpack_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush clear/unpack layout"),
            entries: &[uniform_dyn_entry(0, GPU_CLEAR_UNPACK_BYTES as u64), storage_entry(1, true), storage_entry(2, false)],
        });

        let stroke_assets_scratch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush stroke assets+scratch layout"),
            entries: &[storage_entry(0, true), storage_entry(1, true), storage_entry(2, false)],
        });

        let stroke_batch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush stroke batch layout"),
            entries: &[uniform_dyn_entry(0, GPU_STROKE_PARAMS_BYTES as u64), storage_entry(1, true)],
        });

        let capsule_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush capsule layout"),
            entries: &[uniform_dyn_entry(0, GPU_CAPSULE_PARAMS_BYTES as u64), storage_entry(1, true), storage_entry(2, false)],
        });

        let rect_item_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush rect item layout"),
            entries: &[uniform_dyn_entry(0, GPU_RECT_ITEM_PARAMS_BYTES as u64), storage_entry(1, true), storage_entry(2, false)],
        });

        let pack_tile_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush pack tile layout"),
            entries: &[
                uniform_dyn_entry(0, GPU_TILE_PACK_PARAMS_BYTES as u64),
                storage_entry(1, true),
                storage_entry(2, false),
                storage_entry(3, false),
                storage_entry(4, false),
            ],
        });

        let live_stamp_assets_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush live stamp assets layout"),
            entries: &[storage_entry(0, true), storage_entry(1, true), storage_entry(2, false), storage_entry(3, false)],
        });

        let live_finalize_assets_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush live finalize assets layout"),
            entries: &[storage_entry(0, true), storage_entry(1, true), storage_entry(2, true), storage_entry(3, true)],
        });

        let live_finalize_batch_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("world brush live finalize batch layout"),
            entries: &[
                uniform_dyn_entry(0, GPU_STROKE_PARAMS_BYTES as u64),
                uniform_dyn_entry(1, GPU_LIVE_COMPOSITE_PARAMS_BYTES as u64),
                storage_entry(2, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                storage_entry(4, false),
            ],
        });

        Self {
            uniform_align,
            clear_unpack_layout,
            stroke_assets_scratch_layout,
            stroke_batch_layout,
            capsule_layout,
            rect_item_layout,
            pack_tile_layout,
            live_stamp_assets_layout,
            live_finalize_assets_layout,
            live_finalize_batch_layout,
            clear_or_unpack: OnceLock::new(),
            raster_stroke_fast: OnceLock::new(),
            raster_stroke_blend: OnceLock::new(),
            raster_capsule: OnceLock::new(),
            composite_rect: OnceLock::new(),
            pack_tile: OnceLock::new(),
            live_stamp_committed: OnceLock::new(),
            live_finalize_fast: OnceLock::new(),
            live_finalize_blend: OnceLock::new(),
        }
    }

    fn clear_or_unpack_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.clear_or_unpack.get_or_init(|| {
            let src = format!("{WGSL_TILE_CONSTS}\n{WGSL_KERNEL_CLEAR_OR_UNPACK}");
            build_compute_pipeline(device, "world brush cs_clear_or_unpack_tile", &[Some(&self.clear_unpack_layout)], &src, "cs_clear_or_unpack_tile")
        })
    }

    fn raster_stroke_fast_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.raster_stroke_fast.get_or_init(|| {
            let src = format!(
                "{WGSL_TILE_CONSTS}\n{WGSL_RNG_64}\n{WGSL_BRUSH_TYPES_AND_MASKS}\n{WGSL_SAMPLE_AND_ACCUM}\n{WGSL_COMPOSITE_FAST}\n{WGSL_KERNEL_RASTER_STROKE}"
            );
            build_compute_pipeline(
                device,
                "world brush cs_raster_stroke_tile (fast)",
                &[Some(&self.stroke_assets_scratch_layout), Some(&self.stroke_batch_layout)],
                &src,
                "cs_raster_stroke_tile",
            )
        })
    }

    fn raster_stroke_blend_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.raster_stroke_blend.get_or_init(|| {
            let src = format!(
                "{WGSL_TILE_CONSTS}\n{WGSL_RNG_64}\n{WGSL_BRUSH_TYPES_AND_MASKS}\n{WGSL_SAMPLE_AND_ACCUM}\n{WGSL_COMPOSITE_EXTENDED}\n{WGSL_KERNEL_RASTER_STROKE}"
            );
            build_compute_pipeline(
                device,
                "world brush cs_raster_stroke_tile (blend)",
                &[Some(&self.stroke_assets_scratch_layout), Some(&self.stroke_batch_layout)],
                &src,
                "cs_raster_stroke_tile",
            )
        })
    }

    fn raster_capsule_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.raster_capsule.get_or_init(|| {
            let src = format!("{WGSL_TILE_CONSTS}\n{WGSL_KERNEL_LEGACY_CAPSULE}");
            build_compute_pipeline(device, "world brush cs_raster_legacy_capsule", &[Some(&self.capsule_layout)], &src, "cs_raster_legacy_capsule")
        })
    }

    fn composite_rect_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.composite_rect.get_or_init(|| {
            let src = format!("{WGSL_TILE_CONSTS}\n{WGSL_KERNEL_COMPOSITE_RECT}");
            build_compute_pipeline(device, "world brush cs_composite_rect_item", &[Some(&self.rect_item_layout)], &src, "cs_composite_rect_item")
        })
    }

    fn pack_tile_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.pack_tile.get_or_init(|| {
            let src = format!("{WGSL_TILE_CONSTS}\n{WGSL_RNG_64}\n{WGSL_PACK_HELPERS}\n{WGSL_KERNEL_PACK_LAYER_TILE}");
            build_compute_pipeline(device, "world brush cs_pack_layer_tile", &[Some(&self.pack_tile_layout)], &src, "cs_pack_layer_tile")
        })
    }

    fn live_stamp_committed_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.live_stamp_committed.get_or_init(|| {
            let src = format!("{WGSL_TILE_CONSTS}\n{WGSL_RNG_64}\n{WGSL_BRUSH_TYPES_AND_MASKS}\n{WGSL_SAMPLE_AND_ACCUM}\n{WGSL_KERNEL_LIVE_STAMP}");
            build_compute_pipeline(
                device,
                "world brush cs_live_stamp_committed",
                &[Some(&self.live_stamp_assets_layout), Some(&self.stroke_batch_layout)],
                &src,
                "cs_live_stamp_committed",
            )
        })
    }

    fn live_finalize_fast_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.live_finalize_fast.get_or_init(|| {
            let src = format!(
                "{WGSL_TILE_CONSTS}\n{WGSL_RNG_64}\n{WGSL_PACK_HELPERS}\n{WGSL_BRUSH_TYPES_AND_MASKS}\n{WGSL_SAMPLE_AND_ACCUM}\n{WGSL_COMPOSITE_FAST}\n{WGSL_KERNEL_LIVE_FINALIZE}"
            );
            build_compute_pipeline(
                device,
                "world brush cs_live_finalize_and_composite (fast)",
                &[Some(&self.live_finalize_assets_layout), Some(&self.live_finalize_batch_layout)],
                &src,
                "cs_live_finalize_and_composite",
            )
        })
    }

    fn live_finalize_blend_pipeline(&self, device: &wgpu::Device) -> &wgpu::ComputePipeline {
        self.live_finalize_blend.get_or_init(|| {
            let src = format!(
                "{WGSL_TILE_CONSTS}\n{WGSL_RNG_64}\n{WGSL_PACK_HELPERS}\n{WGSL_BRUSH_TYPES_AND_MASKS}\n{WGSL_SAMPLE_AND_ACCUM}\n{WGSL_COMPOSITE_EXTENDED}\n{WGSL_KERNEL_LIVE_FINALIZE}"
            );
            build_compute_pipeline(
                device,
                "world brush cs_live_finalize_and_composite (blend)",
                &[Some(&self.live_finalize_assets_layout), Some(&self.live_finalize_batch_layout)],
                &src,
                "cs_live_finalize_and_composite",
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn compiled_pipeline_count(&self) -> usize {
        [
            self.clear_or_unpack.get().is_some(),
            self.raster_stroke_fast.get().is_some(),
            self.raster_stroke_blend.get().is_some(),
            self.raster_capsule.get().is_some(),
            self.composite_rect.get().is_some(),
            self.pack_tile.get().is_some(),
            self.live_stamp_committed.get().is_some(),
            self.live_finalize_fast.get().is_some(),
            self.live_finalize_blend.get().is_some(),
        ]
        .into_iter()
        .filter(|&b| b)
        .count()
    }

    #[cfg(test)]
    pub(crate) fn has_raster_stroke_blend_compiled(&self) -> bool {
        self.raster_stroke_blend.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn has_live_finalize_blend_compiled(&self) -> bool {
        self.live_finalize_blend.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn compile_fast_path_for_test(&self, device: &wgpu::Device) {
        let _ = self.clear_or_unpack_pipeline(device);
        let _ = self.raster_stroke_fast_pipeline(device);
        let _ = self.raster_capsule_pipeline(device);
        let _ = self.composite_rect_pipeline(device);
        let _ = self.pack_tile_pipeline(device);
        let _ = self.live_stamp_committed_pipeline(device);
        let _ = self.live_finalize_fast_pipeline(device);
    }

    #[cfg(test)]
    pub(crate) fn compile_all_for_test(&self, device: &wgpu::Device) {
        self.compile_fast_path_for_test(device);
        let _ = self.raster_stroke_blend_pipeline(device);
        let _ = self.live_finalize_blend_pipeline(device);
    }

    pub(crate) fn uniform_align(&self) -> u32 {
        self.uniform_align
    }

    /// Encode one or more tile clears or `Rgba16Unorm` checkpoint unpacks into `dst_scratch`.
    pub(crate) fn encode_clear_or_unpack_tiles(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        dst_scratch: &wgpu::Buffer,
        src_rgba16_buf: &wgpu::Buffer,
        params: &[GpuClearUnpackParams],
    ) -> Result<()> {
        if params.is_empty() {
            return Ok(());
        }
        let ubuf = pack_aligned_uniforms(device, "world brush clear/unpack uniforms", self.uniform_align, params.len(), |i, dst| {
            if let Some(p) = params.get(i) {
                let bytes = p.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush clear/unpack bind"),
            layout: &self.clear_unpack_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_CLEAR_UNPACK_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: src_rgba16_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: dst_scratch.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush clear/unpack pass"), timestamp_writes: None });
        pass.set_pipeline(self.clear_or_unpack_pipeline(device));
        for idx in 0..params.len() {
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(0, &bg, &[offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }

    /// Encode chronological brush strokes into `scratch.layer_scratch` inside a single compute pass.
    pub(crate) fn encode_raster_strokes(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        assets: &GpuBrushAssetPool,
        scratch: &GpuTileScratchPool,
        strokes: &[GpuStrokeParams],
        dabs: &[GpuDab],
    ) -> Result<()> {
        if strokes.is_empty() {
            return Ok(());
        }
        let ubuf = pack_aligned_uniforms(device, "world brush stroke uniforms", self.uniform_align, strokes.len(), |i, dst| {
            if let Some(s) = strokes.get(i) {
                let bytes = s.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let dab_buf = upload_dabs_buffer(device, "world brush stroke dabs", dabs)?;
        let (asset_buf, meta_buf) = assets.buffers();

        let bg0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush stroke assets+scratch bind"),
            layout: &self.stroke_assets_scratch_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: asset_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: meta_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: scratch.layer_scratch.as_entire_binding() },
            ],
        });
        let bg1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush stroke batch bind"),
            layout: &self.stroke_batch_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_STROKE_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: dab_buf.as_entire_binding() },
            ],
        });

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush raster strokes pass"), timestamp_writes: None });
        let mut active_extended: Option<bool> = None;
        for (idx, stroke) in strokes.iter().enumerate() {
            let ext = stroke_needs_extended_blend(stroke);
            if active_extended != Some(ext) {
                pass.set_pipeline(if ext { self.raster_stroke_blend_pipeline(device) } else { self.raster_stroke_fast_pipeline(device) });
                pass.set_bind_group(0, &bg0, &[]);
                active_extended = Some(ext);
            }
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(1, &bg1, &[offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }

    /// Encode legacy (`brush: None`) antialiased capsule strokes into `scratch.layer_scratch`.
    pub(crate) fn encode_raster_legacy_capsules(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scratch: &GpuTileScratchPool,
        capsules: &[GpuCapsuleParams],
        pts: &[[f32; 2]],
    ) -> Result<()> {
        if capsules.is_empty() {
            return Ok(());
        }
        let ubuf = pack_aligned_uniforms(device, "world brush capsule uniforms", self.uniform_align, capsules.len(), |i, dst| {
            if let Some(c) = capsules.get(i) {
                let bytes = c.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let mut pt_bytes = Vec::with_capacity(pts.len().saturating_mul(8).max(8));
        for &[x, y] in pts {
            pt_bytes.extend_from_slice(&x.to_le_bytes());
            pt_bytes.extend_from_slice(&y.to_le_bytes());
        }
        if pt_bytes.is_empty() {
            pt_bytes.resize(8, 0);
        }
        let pt_buf = upload_storage_buffer(device, "world brush capsule pts", &pt_bytes)?;
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush capsule bind"),
            layout: &self.capsule_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_CAPSULE_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: pt_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: scratch.layer_scratch.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush legacy capsules pass"), timestamp_writes: None });
        pass.set_pipeline(self.raster_capsule_pipeline(device));
        for idx in 0..capsules.len() {
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(0, &bg, &[offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }

    /// Encode chronological non-brush rect items (`Fill`, `Blend`, `MediaNearest`, `SummaryBox`).
    pub(crate) fn encode_composite_rect_items(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scratch: &GpuTileScratchPool,
        items: &[GpuRectItemParams],
        payload_bytes: &[u8],
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let ubuf = pack_aligned_uniforms(device, "world brush rect uniforms", self.uniform_align, items.len(), |i, dst| {
            if let Some(it) = items.get(i) {
                let bytes = it.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let data_buf = upload_storage_buffer(device, "world brush rect payload", payload_bytes)?;
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush rect bind"),
            layout: &self.rect_item_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_RECT_ITEM_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: data_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: scratch.layer_scratch.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush composite rect pass"), timestamp_writes: None });
        pass.set_pipeline(self.composite_rect_pipeline(device));
        for idx in 0..items.len() {
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(0, &bg, &[offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }

    /// Encode final (or intermediate `TRL-CHK`) packing of `scratch.layer_scratch` tiles into
    /// aligned `packed_rgba8` and/or `packed_rgba16`. When `clear_nonempty_flags` is true, zeroes
    /// `scratch.nonempty_flags` prior to dispatch.
    pub(crate) fn encode_pack_layer_tiles(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        scratch: &GpuTileScratchPool,
        packs: &[GpuTilePackParams],
        clear_nonempty_flags: bool,
    ) -> Result<()> {
        if packs.is_empty() {
            return Ok(());
        }
        if clear_nonempty_flags {
            encoder.clear_buffer(&scratch.nonempty_flags, 0, None);
        }
        let ubuf = pack_aligned_uniforms(device, "world brush pack uniforms", self.uniform_align, packs.len(), |i, dst| {
            if let Some(p) = packs.get(i) {
                let bytes = p.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush pack bind"),
            layout: &self.pack_tile_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_TILE_PACK_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: scratch.layer_scratch.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: scratch.packed_rgba8.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: scratch.packed_rgba16.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 4, resource: scratch.nonempty_flags.as_entire_binding() },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush pack layer tiles pass"), timestamp_writes: None });
        pass.set_pipeline(self.pack_tile_pipeline(device));
        for idx in 0..packs.len() {
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(0, &bg, &[offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }

    /// Encode incremental committed delta dabs into persistent `live_accum` (+ optional `live_col`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_live_stamp_committed(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        assets: &GpuBrushAssetPool,
        scratch: &GpuTileScratchPool,
        live_accum: &wgpu::Buffer,
        live_col: Option<&wgpu::Buffer>,
        strokes: &[GpuStrokeParams],
        dabs: &[GpuDab],
    ) -> Result<()> {
        if strokes.is_empty() {
            return Ok(());
        }
        let ubuf = pack_aligned_uniforms(device, "world brush live stamp uniforms", self.uniform_align, strokes.len(), |i, dst| {
            if let Some(s) = strokes.get(i) {
                let bytes = s.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let dab_buf = upload_dabs_buffer(device, "world brush live stamp dabs", dabs)?;
        let (asset_buf, meta_buf) = assets.buffers();
        let col_buf = live_col.unwrap_or(&scratch.dummy_storage);

        let bg0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush live stamp assets bind"),
            layout: &self.live_stamp_assets_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: asset_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: meta_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: live_accum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: col_buf.as_entire_binding() },
            ],
        });
        let bg1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush live stamp batch bind"),
            layout: &self.stroke_batch_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_STROKE_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 1, resource: dab_buf.as_entire_binding() },
            ],
        });

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush live stamp pass"), timestamp_writes: None });
        pass.set_pipeline(self.live_stamp_committed_pipeline(device));
        pass.set_bind_group(0, &bg0, &[]);
        for idx in 0..strokes.len() {
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(1, &bg1, &[offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }

    /// Encode ephemeral tail stamping + live finalization + static atlas base compositing +
    /// dithered aligned RGBA8 packing into `dst_packed_rgba8` (typically `scratch.packed_rgba8`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode_live_finalize_and_composite(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        assets: &GpuBrushAssetPool,
        scratch: &GpuTileScratchPool,
        live_accum: &wgpu::Buffer,
        live_col: Option<&wgpu::Buffer>,
        atlas_array_view: &wgpu::TextureView,
        dst_packed_rgba8: &wgpu::Buffer,
        items: &[(GpuStrokeParams, GpuLiveCompositeParams)],
        tail_dabs: &[GpuDab],
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let stroke_ubuf = pack_aligned_uniforms(device, "world brush live fin stroke uniforms", self.uniform_align, items.len(), |i, dst| {
            if let Some((s, _)) = items.get(i) {
                let bytes = s.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let comp_ubuf = pack_aligned_uniforms(device, "world brush live fin comp uniforms", self.uniform_align, items.len(), |i, dst| {
            if let Some((_, c)) = items.get(i) {
                let bytes = c.to_le_bytes();
                if let Some(slot) = dst.get_mut(..bytes.len()) {
                    slot.copy_from_slice(&bytes);
                }
            }
        })?;
        let tail_buf = upload_dabs_buffer(device, "world brush live tail dabs", tail_dabs)?;
        let (asset_buf, meta_buf) = assets.buffers();
        let col_buf = live_col.unwrap_or(&scratch.dummy_storage);

        let bg0 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush live finalize assets bind"),
            layout: &self.live_finalize_assets_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: asset_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: meta_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 2, resource: live_accum.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: col_buf.as_entire_binding() },
            ],
        });
        let bg1 = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("world brush live finalize batch bind"),
            layout: &self.live_finalize_batch_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &stroke_ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_STROKE_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &comp_ubuf,
                        offset: 0,
                        size: wgpu::BufferSize::new(GPU_LIVE_COMPOSITE_PARAMS_BYTES as u64),
                    }),
                },
                wgpu::BindGroupEntry { binding: 2, resource: tail_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(atlas_array_view) },
                wgpu::BindGroupEntry { binding: 4, resource: dst_packed_rgba8.as_entire_binding() },
            ],
        });

        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("world brush live finalize pass"), timestamp_writes: None });
        let mut active_extended: Option<bool> = None;
        for (idx, (stroke, _)) in items.iter().enumerate() {
            let ext = stroke_needs_extended_blend(stroke);
            if active_extended != Some(ext) {
                pass.set_pipeline(if ext { self.live_finalize_blend_pipeline(device) } else { self.live_finalize_fast_pipeline(device) });
                pass.set_bind_group(0, &bg0, &[]);
                active_extended = Some(ext);
            }
            let offset = (idx as u32).saturating_mul(self.uniform_align);
            pass.set_bind_group(1, &bg1, &[offset, offset]);
            pass.dispatch_workgroups(TILE_DISPATCH_GROUPS, TILE_DISPATCH_GROUPS, 1);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Internal Buffer & Pipeline Builders
// ---------------------------------------------------------------------------

fn uniform_dyn_entry(binding: u32, min_size: u64) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: true, min_binding_size: wgpu::BufferSize::new(min_size) },
        count: None,
    }
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only }, has_dynamic_offset: false, min_binding_size: None },
        count: None,
    }
}

fn build_compute_pipeline(
    device: &wgpu::Device,
    label: &str,
    layouts: &[Option<&wgpu::BindGroupLayout>],
    wgsl_source: &str,
    entry_point: &str,
) -> wgpu::ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some(label), source: wgpu::ShaderSource::Wgsl(wgsl_source.into()) });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some(label), bind_group_layouts: layouts, immediate_size: 0 });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        layout: Some(&layout),
        module: &module,
        entry_point: Some(entry_point),
        compilation_options: Default::default(),
        cache: None,
    })
}

fn upload_buffer(device: &wgpu::Device, label: &str, bytes: &[u8], usage: wgpu::BufferUsages) -> Result<wgpu::Buffer> {
    let size = (bytes.len() as u64).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT).max(wgpu::COPY_BUFFER_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor { label: Some(label), size, usage, mapped_at_creation: true });
    let copied = match buffer.slice(..).get_mapped_range_mut() {
        Ok(mut view) if view.len() >= bytes.len() => {
            if !bytes.is_empty() {
                view.slice(..bytes.len()).copy_from_slice(bytes);
            }
            Ok(())
        }
        _ => Err("Shared canvas GPU brush buffer upload failed; retained drawing was not changed".to_string()),
    };
    buffer.unmap();
    copied?;
    Ok(buffer)
}

fn upload_storage_buffer(device: &wgpu::Device, label: &str, bytes: &[u8]) -> Result<wgpu::Buffer> {
    if bytes.is_empty() {
        upload_buffer(device, label, &[0u8; 16], wgpu::BufferUsages::STORAGE)
    } else {
        upload_buffer(device, label, bytes, wgpu::BufferUsages::STORAGE)
    }
}

fn upload_dabs_buffer(device: &wgpu::Device, label: &str, dabs: &[GpuDab]) -> Result<wgpu::Buffer> {
    if dabs.is_empty() {
        return upload_buffer(device, label, &[0u8; GPU_DAB_BYTES], wgpu::BufferUsages::STORAGE);
    }
    let byte_len = dabs.len().checked_mul(GPU_DAB_BYTES).ok_or_else(|| "GPU dab upload buffer size overflow".to_string())?;
    let mut bytes = Vec::with_capacity(byte_len);
    for d in dabs {
        d.write_le_bytes(&mut bytes);
    }
    upload_buffer(device, label, &bytes, wgpu::BufferUsages::STORAGE)
}

fn pack_aligned_uniforms(device: &wgpu::Device, label: &str, align: u32, count: usize, mut write_item: impl FnMut(usize, &mut [u8])) -> Result<wgpu::Buffer> {
    let stride = align as usize;
    let total = count.checked_mul(stride).ok_or_else(|| "GPU brush uniform buffer overflow".to_string())?;
    let mut data = vec![0u8; total.max(stride)];
    for i in 0..count {
        let start = i * stride;
        if let Some(slice) = data.get_mut(start..start + stride) {
            write_item(i, slice);
        }
    }
    upload_buffer(device, label, &data, wgpu::BufferUsages::UNIFORM)
}

// ---------------------------------------------------------------------------
// Modular WGSL Shaders (100% WebGPU-Clean, Zero Storage Textures, Exact Parity Math)
// ---------------------------------------------------------------------------

/// Core tile dimension constants shared by every kernel.
const WGSL_TILE_CONSTS: &str = r#"
const TILE_SIDE: u32 = 260u;
const TILE_PIXELS: u32 = 67600u;
const ALIGNED_ROW_U32S: u32 = 320u;
const ALIGNED_TILE_RGBA8_U32S: u32 = 83200u;
const TILE_RGBA16_U32S: u32 = 135200u;
const GPU_NONE_INDEX: u32 = 0xFFFFFFFFu;
"#;

/// Exact 64-bit integer arithmetic & SplitMix64 RNG matching `photocraft_paint::rng`.
const WGSL_RNG_64: &str = r#"
fn add64(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let lo = a.x + b.x;
    let carry = select(0u, 1u, lo < a.x);
    return vec2<u32>(lo, a.y + b.y + carry);
}

fn mul64(a: vec2<u32>, b: vec2<u32>) -> vec2<u32> {
    let a0 = a.x & 0xFFFFu;
    let a1 = a.x >> 16u;
    let b0 = b.x & 0xFFFFu;
    let b1 = b.x >> 16u;
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 16u) + (p01 & 0xFFFFu) + (p10 & 0xFFFFu);
    let lo = (p00 & 0xFFFFu) | ((mid & 0xFFFFu) << 16u);
    let hi_from_lo = p11 + (p01 >> 16u) + (p10 >> 16u) + (mid >> 16u);
    let hi = hi_from_lo + a.x * b.y + a.y * b.x;
    return vec2<u32>(lo, hi);
}

fn shr64(a: vec2<u32>, s: u32) -> vec2<u32> {
    if (s == 0u) {
        return a;
    }
    if (s >= 32u) {
        return vec2<u32>(a.y >> (s - 32u), 0u);
    }
    return vec2<u32>((a.x >> s) | (a.y << (32u - s)), a.y >> s);
}

fn splitmix64_finalize(x_in: vec2<u32>) -> vec2<u32> {
    var z = x_in;
    z = mul64(z ^ shr64(z, 30u), vec2<u32>(0x1CE4E5B9u, 0xBF58476Du));
    z = mul64(z ^ shr64(z, 27u), vec2<u32>(0x133111EBu, 0x94D049BBu));
    return z ^ shr64(z, 31u);
}

// Matches `photocraft_paint::rng::mix64` verbatim.
fn mix64(z_in: vec2<u32>) -> vec2<u32> {
    let z = add64(z_in, vec2<u32>(0x7F4A7C15u, 0x9E3779B9u));
    return splitmix64_finalize(z);
}

fn hash_u64_to_unit_f32(h: vec2<u32>) -> f32 {
    return f32(h.y >> 8u) * (1.0 / 16777216.0);
}

// Matches `photocraft_paint::rng::hash2` verbatim.
fn hash2(x: i32, y: i32, salt: vec2<u32>) -> f32 {
    let k = vec2<u32>(bitcast<u32>(y), bitcast<u32>(x));
    let sm = mul64(salt, vec2<u32>(0x963EE407u, 0xA24BAED4u));
    return hash_u64_to_unit_f32(mix64(k ^ sm));
}

// Matches Rust `f32::round()` (ties away from zero) for non-negative values.
fn round_half_up(x: f32) -> f32 {
    return floor(x + 0.5);
}
"#;

/// 128-bit world-space dither & premultiplied RGBA8 packer (used only by pack & live finalize kernels).
const WGSL_PACK_HELPERS: &str = r#"
const DITHER_SALT: vec2<u32> = vec2<u32>(0x74686572u, 0x00006469u);

fn add128_u32(v: vec4<u32>, delta: u32) -> vec4<u32> {
    let w0 = v.x + delta;
    let c0 = select(0u, 1u, w0 < v.x);
    let w1 = v.y + c0;
    let c1 = select(0u, 1u, w1 < v.y);
    let w2 = v.z + c1;
    let c2 = select(0u, 1u, w2 < v.z);
    let w3 = v.w + c2;
    return vec4<u32>(w0, w1, w2, w3);
}

// Matches `crates/engine/src/world_brush/rasterize.rs::world_layer_dither_noise` bit-for-bit.
fn world_layer_dither_noise(base_wx: vec4<u32>, base_wy: vec4<u32>, lx: u32, ly: u32, lod: u32, layer: u32) -> f32 {
    let wx = add128_u32(base_wx, lx);
    let wy = add128_u32(base_wy, ly);
    var h = mul64(wx.xy, vec2<u32>(0x7F4A7C15u, 0x9E3779B9u));
    h = h ^ mul64(wy.xy, vec2<u32>(0x1CE4E5B9u, 0xBF58476Du));
    h = h ^ mul64(wx.zw, vec2<u32>(0x133111EBu, 0x94D049BBu));
    h = h ^ mul64(wy.zw, vec2<u32>(0x6659FD93u, 0xD6E8FEB8u));
    h = h ^ (mul64(vec2<u32>(lod, 0u), vec2<u32>(0x27220A95u, 0x517CC1B7u)) ^ DITHER_SALT);
    h = h ^ mul64(vec2<u32>(layer + 1u, 0u), vec2<u32>(0x4F6CDD1Du, 0x2545F491u));
    h = splitmix64_finalize(h);
    return hash_u64_to_unit_f32(h);
}

fn pack_premul_rgba8_u32(px: vec4<f32>, d: f32) -> u32 {
    if (px.a <= 0.0) {
        return 0u;
    }
    let a = u32(round_half_up(clamp(px.a + d, 0.0, 1.0) * 255.0));
    if (a == 0u) {
        return 0u;
    }
    let r = min(u32(round_half_up(clamp(px.r + d, 0.0, 1.0) * 255.0)), a);
    let g = min(u32(round_half_up(clamp(px.g + d, 0.0, 1.0) * 255.0)), a);
    let b = min(u32(round_half_up(clamp(px.b + d, 0.0, 1.0) * 255.0)), a);
    return r | (g << 8u) | (b << 16u) | (a << 24u);
}
"#;

/// Brush POD structs, dab/stroke flags, tip falloff, wet edges, and dual/texture mask combiners.
const WGSL_BRUSH_TYPES_AND_MASKS: &str = r#"
const DAB_FLAG_DUAL: u32 = 1u << 0u;
const DAB_FLAG_SAMPLED: u32 = 1u << 1u;
const DAB_FLAG_ALIASED: u32 = 1u << 2u;
const DAB_FLAG_SQUARE: u32 = 1u << 3u;
const DAB_FLAG_SMALL_SSAA: u32 = 1u << 4u;
const DAB_FLAG_WET: u32 = 1u << 5u;
const DAB_FLAG_NOISE: u32 = 1u << 6u;
const DAB_FLAG_TEX_TIP: u32 = 1u << 7u;
const DAB_FLAG_ALIASED_SSAA: u32 = 1u << 8u;

const STROKE_FLAG_ERASE: u32 = 1u << 0u;
const STROKE_FLAG_BEHIND: u32 = 1u << 1u;
const STROKE_FLAG_PRESERVE_ALPHA: u32 = 1u << 2u;
const STROKE_FLAG_WET_EDGES: u32 = 1u << 3u;
const STROKE_FLAG_HAS_DUAL: u32 = 1u << 4u;
const STROKE_FLAG_HAS_STROKE_TEX: u32 = 1u << 5u;
const STROKE_FLAG_PER_DAB_COLOR: u32 = 1u << 6u;
const STROKE_FLAG_DISSOLVE: u32 = 1u << 7u;
const STROKE_FLAG_ALIASED: u32 = 1u << 8u;

const NOISE_SALT: vec2<u32> = vec2<u32>(0x6F697365u, 0x0000006Eu);
const HEIGHT_REACH: f32 = 12.0;

struct GpuMipMeta {
    offset: u32,
    width: u32,
    height: u32,
    _pad: u32,
}

struct GpuDab {
    x0_x1: u32,
    y0_y1: u32,
    flags: u32,
    tip_meta_idx: u32,

    u0: f32,
    v0: f32,
    du_dx: f32,
    dv_dx: f32,

    du_dy: f32,
    dv_dy: f32,
    alpha: f32,
    opacity: f32,

    p0: f32,
    p1: f32,
    p2: f32,
    p3: f32,

    color: vec4<f32>,

    depth_param: f32,
    inv_rm: f32,
    aux0: f32,
    aux1: f32,
}

struct GpuStrokeParams {
    tile_slot: u32,
    dab_start: u32,
    dab_count: u32,
    flags: u32,

    blend_mode: u32,
    dual_mode: u32,
    tex_mode: u32,
    tex_meta_idx: u32,

    color: vec4<f32>,

    opacity: f32,
    tex_depth: f32,
    dbx: f32,
    dby: f32,

    tex_origin_x: f32,
    tex_origin_y: f32,
    tex_step_x: f32,
    tex_step_y: f32,

    hx0: i32,
    hy0: i32,
    fx0: f32,
    fy0: f32,

    seed_lo: u32,
    seed_hi: u32,
    tile_bx0: f32,
    tile_by0: f32,
}

fn hash_cell(base_cell: i32, base_frac: f32, step: u32, d_step: f32) -> i32 {
    let off = base_frac + f32(step) * d_step;
    return base_cell + i32(floor(off));
}

fn smoothstep_exact(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

fn wet_factor(rn: f32) -> f32 {
    return 0.5 + 0.5 * smoothstep_exact(0.5, 1.0, rn);
}

fn soft_exp(u: f32) -> f32 {
    var g = clamp(1.0 - u / 64.0, 0.0, 1.0);
    g = g * g;
    g = g * g;
    g = g * g;
    g = g * g;
    g = g * g;
    g = g * g;
    return g;
}

fn scaled_tip_falloff(d: f32, core: f32, shoulder: f32) -> f32 {
    if (d <= core) {
        return 1.0;
    }
    let x = (d - core) / shoulder;
    return soft_exp(x * x);
}

fn mask_combine(mode: u32, v: f32, t: f32, d: f32) -> f32 {
    if (v <= 0.0) {
        return 0.0;
    }
    var r = v;
    switch (mode) {
        case 0u: { // Multiply
            r = v * (1.0 - d + d * t);
        }
        case 1u: { // Subtract
            r = max(v - d * (1.0 - t), 0.0);
        }
        case 2u: { // Darken
            r = min(v, 1.0 - d + d * t);
        }
        case 3u: { // Overlay
            let o = select(1.0 - 2.0 * (1.0 - v) * (1.0 - t), 2.0 * v * t, v < 0.5);
            r = v + (o - v) * d;
        }
        case 4u: { // ColorDodge
            let cd = min(v / max(1.0 - t, 1e-3), 1.0);
            r = v + (cd - v) * d;
        }
        case 5u: { // ColorBurn
            let cb = 1.0 - min((1.0 - v) / max(t, 1e-3), 1.0);
            r = v + (cb - v) * d;
        }
        case 6u: { // LinearBurn
            let lb = max(v + t - 1.0, 0.0);
            r = v + (lb - v) * d;
        }
        case 7u: { // HardMix
            let hm = select(0.0, 1.0, v + t > 1.0);
            r = v + (hm - v) * d;
        }
        case 8u: { // LinearHeight
            r = v * clamp((t - (1.0 - d * v)) * 4.0 + 0.5, 0.0, 1.0);
        }
        case 9u: { // Height
            r = select(0.0, v, t >= 1.0 - d * v);
        }
        default: {
            r = v * (1.0 - d + d * t);
        }
    }
    return clamp(r, 0.0, 1.0);
}

fn texture_combine(mode: u32, v: f32, t: f32, d: f32) -> f32 {
    if (v <= 0.0) {
        return 0.0;
    }
    var r = v;
    switch (mode) {
        case 1u: { // Subtract
            r = v - d * t;
        }
        case 4u: { // ColorDodge
            r = v / max(1.0 - d * t, 1e-3);
        }
        case 5u: { // ColorBurn
            r = 1.0 - (1.0 - v) / max(1.0 - d + d * t, 1e-3);
        }
        case 8u: { // LinearHeight
            let reach = HEIGHT_REACH * round_half_up(d * 255.0) / 255.0 * v;
            r = select(reach - t, reach * (1.0 - t), reach < 1.0);
        }
        case 9u: { // Height
            r = HEIGHT_REACH * round_half_up(d * 255.0) / 255.0 * v - t;
        }
        default: {
            return mask_combine(mode, v, t, d);
        }
    }
    return clamp(r, 0.0, 1.0);
}
"#;

/// Fast common-case pixel compositor (`Normal`, `Dissolve`, `Erase`, `Behind`, `preserve_alpha`).
/// Contains zero 33-mode blend branches or HSL math so DX12 FXC compiles it in milliseconds.
const WGSL_COMPOSITE_FAST: &str = r#"
fn composite_brush_pixel(dst: vec4<f32>, src_straight: vec4<f32>, k: f32, flags: u32, _mode: u32) -> vec4<f32> {
    let is_erase = (flags & STROKE_FLAG_ERASE) != 0u;
    let is_behind = ((flags & STROKE_FLAG_BEHIND) != 0u) && !is_erase;
    let preserve_alpha = (flags & STROKE_FLAG_PRESERVE_ALPHA) != 0u;

    if (preserve_alpha) {
        let dst_a = clamp(dst.a, 0.0, 1.0);
        if (dst_a <= 1e-6 || is_behind || is_erase) {
            return dst;
        }
        let sa = clamp(src_straight.a * k, 0.0, 1.0);
        let src_p = src_straight.rgb * sa;
        let keep = clamp(1.0 - sa, 0.0, 1.0);
        return vec4<f32>(clamp(src_p * dst_a + dst.rgb * keep, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
    }

    if (is_erase) {
        let keep = clamp(1.0 - k, 0.0, 1.0);
        return dst * keep;
    }
    let sa = clamp(src_straight.a * k, 0.0, 1.0);
    let src_p = vec4<f32>(src_straight.rgb * sa, sa);
    if (is_behind) {
        let keep = clamp(1.0 - dst.a, 0.0, 1.0);
        return clamp(dst + src_p * keep, vec4<f32>(0.0), vec4<f32>(1.0));
    }
    let keep = clamp(1.0 - sa, 0.0, 1.0);
    return clamp(src_p + dst * keep, vec4<f32>(0.0), vec4<f32>(1.0));
}
"#;

/// Full 33-mode vectorized SIMD brush blend compositor (lazily compiled only on non-Normal strokes).
/// Matches `crates/color/src/blend.rs` & `rasterize.rs::composite_single_brush_pixel` verbatim.
const WGSL_COMPOSITE_EXTENDED: &str = r#"
fn blend_color_burn3(cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    let safe_cs = max(cs, vec3<f32>(1e-20));
    let mid = vec3<f32>(1.0) - min((vec3<f32>(1.0) - cb) / safe_cs, vec3<f32>(1.0));
    let z = select(mid, vec3<f32>(0.0), cs <= vec3<f32>(0.0));
    return select(z, vec3<f32>(1.0), cb >= vec3<f32>(1.0));
}

fn blend_color_dodge3(cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    let safe_d = max(vec3<f32>(1.0) - cs, vec3<f32>(1e-20));
    let mid = min(cb / safe_d, vec3<f32>(1.0));
    let o = select(mid, vec3<f32>(1.0), cs >= vec3<f32>(1.0));
    return select(o, vec3<f32>(0.0), cb <= vec3<f32>(0.0));
}

fn blend_hard_light3(cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    let s = 2.0 * cs - vec3<f32>(1.0);
    let hi = cb + s - cb * s;
    let lo = cb * (2.0 * cs);
    return select(hi, lo, cs <= vec3<f32>(0.5));
}

fn blend_soft_light_ps3(cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    let lo = 2.0 * cb * cs + cb * cb * (vec3<f32>(1.0) - 2.0 * cs);
    let b = max(cb, vec3<f32>(0.0));
    let d = select(sqrt(b), ((16.0 * b - vec3<f32>(12.0)) * b + vec3<f32>(4.0)) * b, b <= vec3<f32>(0.25));
    let hi = 2.0 * cb * (vec3<f32>(1.0) - cs) + d * (2.0 * cs - vec3<f32>(1.0));
    return select(hi, lo, cs <= vec3<f32>(0.5));
}

fn blend_vivid_light_hard_mix3(cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    let edge = vec3<f32>(1e-4);
    let lo_raw = vec3<f32>(1.0) - min((vec3<f32>(1.0) - cb) / max(2.0 * cs, vec3<f32>(1e-20)), vec3<f32>(1.0));
    let lo_z = select(lo_raw, vec3<f32>(0.0), cs <= vec3<f32>(0.0));
    let lo = select(lo_z, vec3<f32>(1.0), cb >= vec3<f32>(1.0) - edge);
    let hi_raw = min(cb / max(2.0 * (vec3<f32>(1.0) - cs), vec3<f32>(1e-20)), vec3<f32>(1.0));
    let hi_o = select(hi_raw, vec3<f32>(1.0), cs >= vec3<f32>(1.0));
    let hi = select(hi_o, vec3<f32>(0.0), cb <= edge);
    return select(hi, lo, cs <= vec3<f32>(0.5));
}

fn blend_reflect3(cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    let raw = min((cb * cb) / max(vec3<f32>(1.0) - cs, vec3<f32>(1e-20)), vec3<f32>(1.0));
    return select(raw, vec3<f32>(1.0), cs >= vec3<f32>(1.0));
}

fn blend_lum(c: vec3<f32>) -> f32 {
    return 0.3 * c.r + 0.59 * c.g + 0.11 * c.b;
}

fn blend_sat(c: vec3<f32>) -> f32 {
    return max(max(c.r, c.g), c.b) - min(min(c.r, c.g), c.b);
}

fn blend_clip_color(c_in: vec3<f32>) -> vec3<f32> {
    let l = blend_lum(c_in);
    let n = min(min(c_in.r, c_in.g), c_in.b);
    let x = max(max(c_in.r, c_in.g), c_in.b);
    var out = c_in;
    if (n < 0.0) {
        let d = l - n;
        if (l > 0.0 && d > 0.0) {
            out = vec3<f32>(l) + (out - vec3<f32>(l)) * (l / d);
        } else {
            out = vec3<f32>(l);
        }
    }
    if (x > 1.0) {
        let d = x - l;
        if (l < 1.0 && d > 0.0) {
            out = vec3<f32>(l) + (out - vec3<f32>(l)) * ((1.0 - l) / d);
        } else {
            out = vec3<f32>(l);
        }
    }
    return out;
}

fn blend_set_lum(c: vec3<f32>, l: f32) -> vec3<f32> {
    let d = l - blend_lum(c);
    return blend_clip_color(c + vec3<f32>(d));
}

fn blend_set_sat(c: vec3<f32>, s: f32) -> vec3<f32> {
    let mx = max(max(c.r, c.g), c.b);
    let mn = min(min(c.r, c.g), c.b);
    if (mx > mn) {
        return (c - vec3<f32>(mn)) * s / (mx - mn);
    }
    return vec3<f32>(0.0);
}

fn blend_rgb(mode: u32, cb: vec3<f32>, cs: vec3<f32>) -> vec3<f32> {
    switch (mode) {
        case 0u, 1u: { return cs; } // Normal, Dissolve
        case 2u: { return min(cb, cs); } // Darken
        case 3u: { return cb * cs; } // Multiply
        case 4u: { return blend_color_burn3(cb, cs); } // ColorBurn
        case 5u: { return max(cb + cs - vec3<f32>(1.0), vec3<f32>(0.0)); } // LinearBurn
        case 6u: { return select(cb, cs, blend_lum(cs) < blend_lum(cb)); } // DarkerColor
        case 7u: { return max(cb, cs); } // Lighten
        case 8u: { return cb + cs - cb * cs; } // Screen
        case 9u: { return blend_color_dodge3(cb, cs); } // ColorDodge
        case 10u: { return min(cb + cs, vec3<f32>(1.0)); } // LinearDodge
        case 11u: { return select(cb, cs, blend_lum(cs) > blend_lum(cb)); } // LighterColor
        case 12u: { return blend_hard_light3(cs, cb); } // Overlay
        case 13u: { return blend_soft_light_ps3(cb, cs); } // SoftLight
        case 14u: { return blend_hard_light3(cb, cs); } // HardLight
        case 15u: { // VividLight
            let lo = blend_color_burn3(cb, 2.0 * cs);
            let hi = blend_color_dodge3(cb, 2.0 * (cs - vec3<f32>(0.5)));
            let mid = select(hi, lo, cs <= vec3<f32>(0.5));
            let hi_c = select(mid, vec3<f32>(1.0), cs >= vec3<f32>(1.0));
            return select(hi_c, vec3<f32>(0.0), cs <= vec3<f32>(0.0));
        }
        case 16u: { return clamp(cb + 2.0 * cs - vec3<f32>(1.0), vec3<f32>(0.0), vec3<f32>(1.0)); } // LinearLight
        case 17u: { return select(max(cb, 2.0 * cs - vec3<f32>(1.0)), min(cb, 2.0 * cs), cs <= vec3<f32>(0.5)); } // PinLight
        case 18u: { return select(vec3<f32>(0.0), vec3<f32>(1.0), blend_vivid_light_hard_mix3(cb, cs) >= vec3<f32>(0.5 - 1e-6)); } // HardMix
        case 19u: { return abs(cb - cs); } // Difference
        case 20u: { return cb + cs - 2.0 * cb * cs; } // Exclusion
        case 21u: { return max(cb - cs, vec3<f32>(0.0)); } // Subtract
        case 22u: { // Divide
            let raw = min(cb / max(cs, vec3<f32>(1e-20)), vec3<f32>(1.0));
            let zero_cs = select(vec3<f32>(1.0), vec3<f32>(0.0), cb <= vec3<f32>(0.0));
            return select(raw, zero_cs, cs <= vec3<f32>(0.0));
        }
        case 23u: { return blend_set_lum(blend_set_sat(cs, blend_sat(cb)), blend_lum(cb)); } // Hue
        case 24u: { return blend_set_lum(blend_set_sat(cb, blend_sat(cs)), blend_lum(cb)); } // Saturation
        case 25u: { return blend_set_lum(cs, blend_lum(cb)); } // Color
        case 26u: { return blend_set_lum(cb, blend_lum(cs)); } // Luminosity
        case 27u: { return blend_reflect3(cb, cs); } // Reflect
        case 28u: { return blend_reflect3(cs, cb); } // Glow
        case 29u: { return vec3<f32>(1.0) - abs(vec3<f32>(1.0) - cb - cs); } // Negation
        case 30u: { // Xor
            let b = vec3<u32>(floor(clamp(cb, vec3<f32>(0.0), vec3<f32>(1.0)) * 255.0 + vec3<f32>(0.5)));
            let s = vec3<u32>(floor(clamp(cs, vec3<f32>(0.0), vec3<f32>(1.0)) * 255.0 + vec3<f32>(0.5)));
            return vec3<f32>(b ^ s) / 255.0;
        }
        case 31u: { // PaintNetColorBurn
            let raw = max(vec3<f32>(1.0) - (vec3<f32>(1.0) - cb) / max(cs, vec3<f32>(1e-20)), vec3<f32>(0.0));
            return select(raw, vec3<f32>(0.0), cs <= vec3<f32>(0.0));
        }
        case 32u: { // PaintNetColorDodge
            let raw = min(cb / max(vec3<f32>(1.0) - cs, vec3<f32>(1e-20)), vec3<f32>(1.0));
            return select(raw, vec3<f32>(1.0), cs >= vec3<f32>(1.0));
        }
        default: { return cs; }
    }
}

fn composite_brush_pixel(dst: vec4<f32>, src_straight: vec4<f32>, k: f32, flags: u32, mode: u32) -> vec4<f32> {
    let is_erase = (flags & STROKE_FLAG_ERASE) != 0u;
    let is_behind = ((flags & STROKE_FLAG_BEHIND) != 0u) && !is_erase;
    let preserve_alpha = (flags & STROKE_FLAG_PRESERVE_ALPHA) != 0u;
    let direct_premul = is_erase || is_behind || (mode == 0u) || (mode == 1u);

    if (direct_premul) {
        if (preserve_alpha) {
            let dst_a = clamp(dst.a, 0.0, 1.0);
            if (dst_a <= 1e-6 || is_behind || is_erase) {
                return dst;
            }
            let sa = clamp(src_straight.a * k, 0.0, 1.0);
            let src_p = src_straight.rgb * sa;
            let keep = clamp(1.0 - sa, 0.0, 1.0);
            return vec4<f32>(clamp(src_p * dst_a + dst.rgb * keep, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
        }
        if (is_erase) {
            let keep = clamp(1.0 - k, 0.0, 1.0);
            return dst * keep;
        }
        let sa = clamp(src_straight.a * k, 0.0, 1.0);
        let src_p = vec4<f32>(src_straight.rgb * sa, sa);
        if (is_behind) {
            let keep = clamp(1.0 - dst.a, 0.0, 1.0);
            return clamp(dst + src_p * keep, vec4<f32>(0.0), vec4<f32>(1.0));
        }
        let keep = clamp(1.0 - sa, 0.0, 1.0);
        return clamp(src_p + dst * keep, vec4<f32>(0.0), vec4<f32>(1.0));
    }

    let dst_a = clamp(dst.a, 0.0, 1.0);
    if (preserve_alpha && dst_a <= 1e-6) {
        return dst;
    }
    let as_ = src_straight.a * k;
    if (as_ <= 0.0) {
        return dst;
    }
    var dst_rgb = vec3<f32>(0.0);
    if (dst_a > 1e-6) {
        dst_rgb = clamp(dst.rgb / dst_a, vec3<f32>(0.0), vec3<f32>(1.0));
    }
    let b = blend_rgb(mode, dst_rgb, src_straight.rgb);
    if (preserve_alpha) {
        let out_rgb = (1.0 - as_) * dst_rgb + as_ * b;
        return vec4<f32>(clamp(out_rgb * dst_a, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
    }
    let ao = as_ + dst_a * (1.0 - as_);
    if (ao <= 0.0) {
        return vec4<f32>(0.0);
    }
    let premul = (1.0 - as_) * dst_a * dst_rgb + (1.0 - dst_a) * as_ * src_straight.rgb + as_ * dst_a * b;
    let out_rgb = premul / ao;
    let a = clamp(ao, 0.0, 1.0);
    return vec4<f32>(clamp(out_rgb * a, vec3<f32>(0.0), vec3<f32>(1.0)), a);
}
"#;

/// Shared asset samplers and dab evaluator bound at `@group(0) @binding(0..1)` and `@group(1) @binding(0)`.
const WGSL_SAMPLE_AND_ACCUM: &str = r#"
@group(0) @binding(0) var<storage, read> asset_f32: array<f32>;
@group(0) @binding(1) var<storage, read> mip_meta: array<GpuMipMeta>;
@group(1) @binding(0) var<uniform> stroke: GpuStrokeParams;

fn subpixel_off(i: u32) -> f32 {
    return (f32(i) - 1.5) * 0.25;
}

fn sample_mip_clamped(meta_idx: u32, u: f32, v: f32) -> f32 {
    if (meta_idx == GPU_NONE_INDEX) {
        return 0.0;
    }
    let info = mip_meta[meta_idx];
    let w = i32(info.width);
    let h = i32(info.height);
    if (w <= 0 || h <= 0) {
        return 0.0;
    }
    let fx = u * f32(w) - 0.5;
    let fy = v * f32(h) - 0.5;
    let x0f = floor(fx);
    let y0f = floor(fy);
    let tx = fx - x0f;
    let ty = fy - y0f;
    let x0 = i32(x0f);
    let y0 = i32(y0f);
    let base = info.offset;
    let wu = info.width;

    var p00 = 0.0;
    if (x0 >= 0 && y0 >= 0 && x0 < w && y0 < h) {
        p00 = asset_f32[base + u32(y0) * wu + u32(x0)];
    }
    var p10 = 0.0;
    if (x0 + 1 >= 0 && y0 >= 0 && x0 + 1 < w && y0 < h) {
        p10 = asset_f32[base + u32(y0) * wu + u32(x0 + 1)];
    }
    var p01 = 0.0;
    if (x0 >= 0 && y0 + 1 >= 0 && x0 < w && y0 + 1 < h) {
        p01 = asset_f32[base + u32(y0 + 1) * wu + u32(x0)];
    }
    var p11 = 0.0;
    if (x0 + 1 >= 0 && y0 + 1 >= 0 && x0 + 1 < w && y0 + 1 < h) {
        p11 = asset_f32[base + u32(y0 + 1) * wu + u32(x0 + 1)];
    }
    let a = p00 + (p10 - p00) * tx;
    let b = p01 + (p11 - p01) * tx;
    return a + (b - a) * ty;
}

fn rem_euclid_f32(a: f32, m: f32) -> f32 {
    return a - floor(a / m) * m;
}

fn sample_pattern(meta_idx: u32, lx: u32, ly: u32) -> f32 {
    if (meta_idx == GPU_NONE_INDEX) {
        return 1.0;
    }
    let info = mip_meta[meta_idx];
    let w = info.width;
    let h = info.height;
    if (w == 0u || h == 0u) {
        return 1.0;
    }
    let wf = f32(w);
    let hf = f32(h);
    let fx = rem_euclid_f32(stroke.tex_origin_x + f32(lx) * stroke.tex_step_x - 0.5, wf);
    let fy = rem_euclid_f32(stroke.tex_origin_y + f32(ly) * stroke.tex_step_y - 0.5, hf);
    let x0f = floor(fx);
    let y0f = floor(fy);
    let tx = fx - x0f;
    let ty = fy - y0f;
    let wi = i32(w);
    let hi = i32(h);
    let ux0 = u32(((i32(x0f) % wi) + wi) % wi);
    let uy0 = u32(((i32(y0f) % hi) + hi) % hi);
    let ux1 = select(ux0 + 1u, 0u, ux0 + 1u >= w);
    let uy1 = select(uy0 + 1u, 0u, uy0 + 1u >= h);
    let base = info.offset;
    let r0 = base + uy0 * w;
    let r1 = base + uy1 * w;
    let p00 = asset_f32[r0 + ux0];
    let p10 = asset_f32[r0 + ux1];
    let p01 = asset_f32[r1 + ux0];
    let p11 = asset_f32[r1 + ux1];
    let a = p00 + (p10 - p00) * tx;
    let b = p01 + (p11 - p01) * tx;
    return a + (b - a) * ty;
}

struct DabSample {
    hit: bool,
    val: f32,
    rn: f32,
}

fn eval_dab(d: GpuDab, lx: u32, ly: u32) -> DabSample {
    let f = d.flags;
    let lxf = f32(lx);
    let lyf = f32(ly);
    let is_sampled = (f & DAB_FLAG_SAMPLED) != 0u;
    let is_aliased = (f & DAB_FLAG_ALIASED) != 0u;
    let is_square = (f & DAB_FLAG_SQUARE) != 0u;
    // Runtime-bounded `16u` (every dab reaching `eval_dab` satisfies `x0 <= lx < 260`) keeps
    // DX12 FXC from statically unrolling all three 16-sample SSAA loops inside the dab loop.
    let ssaa_n = select(16u, 0u, (d.x0_x1 & 0xFFFFu) == 0xFFFFu);

    // 1. Aliased Square (`Pixel Square` etc.)
    if (is_aliased && is_square && !is_sampled) {
        if ((f & DAB_FLAG_ALIASED_SSAA) != 0u) {
            var hits = 0u;
            for (var si = 0u; si < ssaa_n; si += 1u) {
                let sdy = floor(d.p2 + d.v0 + (lyf + subpixel_off(si >> 2u)) * stroke.dby) + 0.5 - d.p2;
                let sdx = floor(d.p1 + d.u0 + (lxf + subpixel_off(si & 3u)) * stroke.dbx) + 0.5 - d.p1;
                if (abs(sdy) < d.p0 && abs(sdx) < d.p0) {
                    hits += 1u;
                }
            }
            return DabSample(hits > 0u, f32(hits) / 16.0, 0.0);
        }
        let sdx = floor(d.p1 + d.u0 + lxf * stroke.dbx) + 0.5 - d.p1;
        let sdy = floor(d.p2 + d.v0 + lyf * stroke.dby) + 0.5 - d.p2;
        let inside = (abs(sdx) < d.p0) && (abs(sdy) < d.p0);
        return DabSample(inside, select(0.0, 1.0, inside), 0.0);
    }

    // 2. Sampled Tip (procedural or imported bitmap mip chain)
    if (is_sampled) {
        var txp: f32;
        var typ: f32;
        if (is_aliased) {
            let sdx = floor(d.p2 + d.u0 + lxf * stroke.dbx) + 0.5 - d.p2;
            let sdy = floor(d.p3 + d.v0 + lyf * stroke.dby) + 0.5 - d.p3;
            txp = sdx * d.du_dx + sdy * d.du_dy + 0.5 * d.p0;
            typ = sdx * d.dv_dx + sdy * d.dv_dy + 0.5 * d.p1;
        } else {
            txp = d.u0 + lxf * d.du_dx + lyf * d.du_dy;
            typ = d.v0 + lxf * d.dv_dx + lyf * d.dv_dy;
        }
        if (txp < -1.0 || typ < -1.0 || txp > d.p0 + 1.0 || typ > d.p1 + 1.0) {
            return DabSample(false, 0.0, 0.0);
        }
        let s = sample_mip_clamped(d.tip_meta_idx, txp / d.p0, typ / d.p1);
        let val = select(s, select(0.0, 1.0, s >= 0.5), is_aliased);
        return DabSample(val > 0.0, val, 1.0 - s);
    }

    // 3. Aliased Round (`Hard Pencil` etc.)
    if (is_aliased) {
        if ((f & DAB_FLAG_ALIASED_SSAA) != 0u) {
            var hits = 0u;
            for (var si = 0u; si < ssaa_n; si += 1u) {
                let sdy = floor(d.p2 + d.v0 + (lyf + subpixel_off(si >> 2u)) * stroke.dby) + 0.5 - d.p2;
                let sdx = floor(d.p1 + d.u0 + (lxf + subpixel_off(si & 3u)) * stroke.dbx) + 0.5 - d.p1;
                let tu = sdx * d.du_dx + sdy * d.du_dy;
                let tv = sdx * d.dv_dx + sdy * d.dv_dy;
                if (sqrt(tu * tu + tv * tv) <= d.p0) {
                    hits += 1u;
                }
            }
            return DabSample(hits > 0u, f32(hits) / 16.0, 0.0);
        }
        let sdx = floor(d.p1 + d.u0 + lxf * stroke.dbx) + 0.5 - d.p1;
        let sdy = floor(d.p2 + d.v0 + lyf * stroke.dby) + 0.5 - d.p2;
        let tu = sdx * d.du_dx + sdy * d.du_dy;
        let tv = sdx * d.dv_dx + sdy * d.dv_dy;
        let d2 = tu * tu + tv * tv;
        if (d2 >= d.p3 * d.p3) {
            return DabSample(false, 0.0, 0.0);
        }
        let dd = sqrt(d2);
        let val = select(0.0, 1.0, dd <= d.p0);
        return DabSample(val > 0.0, val, dd * d.inv_rm);
    }

    // 4. Computed Round Tip (standard or 4x4 small-tip area SSAA)
    let u = d.u0 + lxf * d.du_dx + lyf * d.du_dy;
    let v = d.v0 + lxf * d.dv_dx + lyf * d.dv_dy;
    let d2 = u * u + v * v;
    if (d2 >= d.p2 * d.p2) {
        return DabSample(false, 0.0, 0.0);
    }
    if ((f & DAB_FLAG_SMALL_SSAA) != 0u) {
        var sum = 0.0;
        for (var si = 0u; si < ssaa_n; si += 1u) {
            let oy = subpixel_off(si >> 2u);
            let ox = subpixel_off(si & 3u);
            let su = u + oy * d.du_dy + ox * d.du_dx;
            let sv = v + oy * d.dv_dy + ox * d.dv_dx;
            sum += scaled_tip_falloff(sqrt(su * su + sv * sv), d.p0, d.p1);
        }
        let val = sum / 16.0;
        return DabSample(val > 0.0, val, sqrt(d2) * d.inv_rm);
    }
    let dd = sqrt(d2);
    let val = scaled_tip_falloff(dd, d.p0, d.p1) * d.p3;
    return DabSample(val > 0.0, val, dd * d.inv_rm);
}

struct AccumRegs {
    cov: f32,
    depth: f32,
    dual: f32,
    col: vec4<f32>,
}

fn accumulate_one_dab(acc_in: AccumRegs, d: GpuDab, lx: u32, ly: u32) -> AccumRegs {
    var acc = acc_in;
    let x0 = d.x0_x1 & 0xFFFFu;
    let x1 = d.x0_x1 >> 16u;
    let y0 = d.y0_y1 & 0xFFFFu;
    let y1 = d.y0_y1 >> 16u;
    if (lx < x0 || lx >= x1 || ly < y0 || ly >= y1) {
        return acc;
    }
    let is_dual = (d.flags & DAB_FLAG_DUAL) != 0u;
    let is_wet = (d.flags & DAB_FLAG_WET) != 0u;
    let per_dab_col = (stroke.flags & STROKE_FLAG_PER_DAB_COLOR) != 0u;
    if (!is_dual && !is_wet && !per_dab_col && acc.cov >= d.opacity) {
        return acc;
    }

    let ds = eval_dab(d, lx, ly);
    if (!ds.hit || ds.val <= 0.0) {
        return acc;
    }
    var val = ds.val;
    if ((d.flags & DAB_FLAG_NOISE) != 0u && val < 1.0) {
        let hx = hash_cell(stroke.hx0, stroke.fx0, lx, stroke.dbx);
        let hy = hash_cell(stroke.hy0, stroke.fy0, ly, stroke.dby);
        let n = hash2(hx, hy, NOISE_SALT);
        let hard = select(0.0, 1.0, n < val);
        val += (hard - val) * 0.7;
    }
    if ((d.flags & DAB_FLAG_TEX_TIP) != 0u) {
        let t = sample_pattern(stroke.tex_meta_idx, lx, ly);
        val = texture_combine(stroke.tex_mode, val, t, d.depth_param);
    }
    let v = val * d.alpha;
    if (v <= 0.0) {
        return acc;
    }

    if (is_dual) {
        if (1.0 > acc.dual) {
            acc.dual = acc.dual + v * (1.0 - acc.dual);
        }
        return acc;
    }
    if (is_wet) {
        acc.depth = max(acc.depth, clamp(1.0 - ds.rn, 0.0, 1.0));
    }
    let c = acc.cov;
    let nv = select(c, c + v * (d.opacity - c), d.opacity > c);
    if (nv > c) {
        if (per_dab_col) {
            let k = select(0.0, (nv - c) / (1.0 - c), c < 1.0);
            acc.col = d.color * k + acc.col * (1.0 - k);
        }
        acc.cov = nv;
    }
    return acc;
}
"#;

const WGSL_KERNEL_CLEAR_OR_UNPACK: &str = r#"
struct GpuClearUnpackParams {
    tile_slot: u32,
    mode: u32,
    src_u32_offset: u32,
    _pad: u32,
}

@group(0) @binding(0) var<uniform> params: GpuClearUnpackParams;
@group(0) @binding(1) var<storage, read> src_rgba16: array<u32>;
@group(0) @binding(2) var<storage, read_write> layer_scratch: array<vec4<f32>>;

@compute @workgroup_size(8, 8, 1)
fn cs_clear_or_unpack_tile(@builtin(global_invocation_id) gid: vec3<u32>) {
    let lx = gid.x;
    let ly = gid.y;
    if (lx >= TILE_SIDE || ly >= TILE_SIDE) {
        return;
    }
    let px_idx = ly * TILE_SIDE + lx;
    let dst_idx = params.tile_slot * TILE_PIXELS + px_idx;
    if (params.mode == 0u) {
        layer_scratch[dst_idx] = vec4<f32>(0.0);
        return;
    }
    let off = params.src_u32_offset + px_idx * 2u;
    let w0 = src_rgba16[off];
    let w1 = src_rgba16[off + 1u];
    let a_u = w1 >> 16u;
    if (a_u == 0u) {
        layer_scratch[dst_idx] = vec4<f32>(0.0);
        return;
    }
    let inv = 1.0 / 65535.0;
    let a = f32(a_u) * inv;
    let r = min(f32(w0 & 0xFFFFu) * inv, a);
    let g = min(f32(w0 >> 16u) * inv, a);
    let b = min(f32(w1 & 0xFFFFu) * inv, a);
    layer_scratch[dst_idx] = vec4<f32>(r, g, b, a);
}
"#;

const WGSL_KERNEL_RASTER_STROKE: &str = r#"
@group(0) @binding(2) var<storage, read_write> layer_scratch: array<vec4<f32>>;

@group(1) @binding(1) var<storage, read> dabs: array<GpuDab>;

var<workgroup> wg_dabs: array<GpuDab, 32>;
var<workgroup> wg_hit_mask: atomic<u32>;

@compute @workgroup_size(8, 8, 1)
fn cs_raster_stroke_tile(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) tid: u32,
    @builtin(global_invocation_id) gid: vec3<u32>,
) {
    let lx = gid.x;
    let ly = gid.y;
    let in_tile = (lx < TILE_SIDE) && (ly < TILE_SIDE);
    let wg_x0 = wid.x * 8u;
    let wg_y0 = wid.y * 8u;
    let wg_x1 = wg_x0 + 8u;
    let wg_y1 = wg_y0 + 8u;

    var acc = AccumRegs(0.0, 0.0, 0.0, vec4<f32>(0.0));

    let total_dabs = stroke.dab_count;
    for (var chunk_base: u32 = 0u; chunk_base < total_dabs; chunk_base += 32u) {
        if (tid == 0u) {
            atomicStore(&wg_hit_mask, 0u);
        }
        workgroupBarrier();

        if (tid < 32u) {
            let di = chunk_base + tid;
            if (di < total_dabs) {
                let d = dabs[stroke.dab_start + di];
                wg_dabs[tid] = d;
                let dx0 = d.x0_x1 & 0xFFFFu;
                let dx1 = d.x0_x1 >> 16u;
                let dy0 = d.y0_y1 & 0xFFFFu;
                let dy1 = d.y0_y1 >> 16u;
                if (dx0 < wg_x1 && dx1 > wg_x0 && dy0 < wg_y1 && dy1 > wg_y0) {
                    atomicOr(&wg_hit_mask, 1u << tid);
                }
            }
        }
        workgroupBarrier();

        var mask = atomicLoad(&wg_hit_mask);
        if (in_tile) {
            while (mask != 0u) {
                let idx = countTrailingZeros(mask);
                mask = mask & (mask - 1u);
                acc = accumulate_one_dab(acc, wg_dabs[idx], lx, ly);
            }
        }
        workgroupBarrier();
    }

    if (!in_tile || acc.cov <= 0.0) {
        return;
    }

    var m = acc.cov;
    if ((stroke.flags & STROKE_FLAG_WET_EDGES) != 0u) {
        m = acc.cov * wet_factor(1.0 - acc.depth);
    }
    if ((stroke.flags & STROKE_FLAG_HAS_DUAL) != 0u) {
        m = mask_combine(stroke.dual_mode, m, acc.dual, 1.0);
    }
    if ((stroke.flags & STROKE_FLAG_HAS_STROKE_TEX) != 0u) {
        let t = sample_pattern(stroke.tex_meta_idx, lx, ly);
        m = texture_combine(stroke.tex_mode, m, t, stroke.tex_depth);
    }
    var k = clamp(m * stroke.opacity, 0.0, 1.0);
    if (k <= 0.0) {
        return;
    }
    if ((stroke.flags & STROKE_FLAG_DISSOLVE) != 0u) {
        let hx = hash_cell(stroke.hx0, stroke.fx0, lx, stroke.dbx);
        let hy = hash_cell(stroke.hy0, stroke.fy0, ly, stroke.dby);
        k = select(0.0, 1.0, hash2(hx, hy, vec2<u32>(stroke.seed_lo, stroke.seed_hi)) < k);
        if (k <= 0.0) {
            return;
        }
    }

    var src_straight = stroke.color;
    if ((stroke.flags & STROKE_FLAG_PER_DAB_COLOR) != 0u) {
        src_straight = clamp(acc.col / acc.cov, vec4<f32>(0.0), vec4<f32>(1.0));
    }

    let idx = stroke.tile_slot * TILE_PIXELS + ly * TILE_SIDE + lx;
    let dst = layer_scratch[idx];
    layer_scratch[idx] = composite_brush_pixel(dst, src_straight, k, stroke.flags, stroke.blend_mode);
}
"#;

const WGSL_KERNEL_LEGACY_CAPSULE: &str = r#"
const CAPSULE_FLAG_ERASE: u32 = 1u << 0u;
const CAPSULE_FLAG_PRESERVE_ALPHA: u32 = 1u << 1u;

struct GpuCapsuleParams {
    tile_slot: u32,
    pt_start: u32,
    pt_count: u32,
    flags: u32,
    outer: f32,
    sub_scale: f32,
    _pad0: u32,
    _pad1: u32,
    color: vec4<f32>,
}

@group(0) @binding(0) var<uniform> cap: GpuCapsuleParams;
@group(0) @binding(1) var<storage, read> pts: array<vec2<f32>>;
@group(0) @binding(2) var<storage, read_write> layer_scratch: array<vec4<f32>>;

@compute @workgroup_size(8, 8, 1)
fn cs_raster_legacy_capsule(@builtin(global_invocation_id) gid: vec3<u32>) {
    let lx = gid.x;
    let ly = gid.y;
    if (lx >= TILE_SIDE || ly >= TILE_SIDE || cap.pt_count == 0u) {
        return;
    }
    let p = vec2<f32>(f32(lx) + 0.5, f32(ly) + 0.5);
    let outer = cap.outer;
    let outer2 = outer * outer;
    var cov = 0.0;

    if (cap.pt_count == 1u) {
        let a = pts[cap.pt_start];
        let r = p - a;
        let d2 = dot(r, r);
        if (d2 < outer2) {
            cov = clamp(outer - sqrt(d2), 0.0, 1.0) * cap.sub_scale;
        }
    } else {
        let segs = cap.pt_count - 1u;
        for (var i: u32 = 0u; i < segs; i += 1u) {
            let a = pts[cap.pt_start + i];
            let b = pts[cap.pt_start + i + 1u];
            let ab = b - a;
            let len2 = dot(ab, ab);
            var d2: f32;
            if (len2 <= 1e-18) {
                let r = p - a;
                d2 = dot(r, r);
            } else {
                let t = clamp(dot(p - a, ab) / len2, 0.0, 1.0);
                let r = p - (a + ab * t);
                d2 = dot(r, r);
            }
            if (d2 < outer2) {
                cov = max(cov, clamp(outer - sqrt(d2), 0.0, 1.0) * cap.sub_scale);
            }
        }
    }

    if (cov <= 0.0) {
        return;
    }
    let idx = cap.tile_slot * TILE_PIXELS + ly * TILE_SIDE + lx;
    var dst = layer_scratch[idx];
    let is_erase = (cap.flags & CAPSULE_FLAG_ERASE) != 0u;
    let preserve_alpha = (cap.flags & CAPSULE_FLAG_PRESERVE_ALPHA) != 0u;
    if (is_erase) {
        if (!preserve_alpha) {
            dst = dst * (1.0 - cov);
        }
    } else if (preserve_alpha) {
        let dst_a = clamp(dst.a, 0.0, 1.0);
        if (dst_a > 1e-6) {
            let a = clamp(cov * cap.color.a, 0.0, 1.0);
            let inv = 1.0 - a;
            dst = vec4<f32>(clamp((cap.color.rgb * dst_a) * a + dst.rgb * inv, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
        }
    } else {
        let a = clamp(cov * cap.color.a, 0.0, 1.0);
        let inv = 1.0 - a;
        dst = vec4<f32>(cap.color.rgb * a + dst.rgb * inv, a + dst.a * inv);
    }
    layer_scratch[idx] = dst;
}
"#;

const WGSL_KERNEL_COMPOSITE_RECT: &str = r#"
const RECT_KIND_FILL: u32 = 0u;
const RECT_KIND_BLEND: u32 = 1u;
const RECT_KIND_MEDIA_NEAREST: u32 = 2u;
const RECT_KIND_SUMMARY_BOX: u32 = 3u;
const RECT_FLAG_PRESERVE_ALPHA: u32 = 1u << 0u;
const RECT_FLAG_PREMUL_SRC: u32 = 1u << 1u;
const RECT_FLAG_BILINEAR_SRC: u32 = 1u << 2u;

struct GpuRectItemParams {
    tile_slot: u32,
    kind: u32,
    flags: u32,
    src_w: u32,

    src_h: u32,
    rgba_byte_offset: u32,
    mask_byte_offset: u32,
    _pad: u32,

    start_x: f32,
    start_y: f32,
    size_x: f32,
    size_y: f32,

    bounds: vec4<u32>,
    color: vec4<f32>,
}

@group(0) @binding(0) var<uniform> item: GpuRectItemParams;
@group(0) @binding(1) var<storage, read> rect_words: array<u32>;
@group(0) @binding(2) var<storage, read_write> layer_scratch: array<vec4<f32>>;

fn read_u8(byte_off: u32) -> u32 {
    let word = rect_words[byte_off >> 2u];
    return (word >> ((byte_off & 3u) * 8u)) & 0xFFu;
}

fn read_gray_f32(base_off: u32, x: u32, y: u32, w: u32) -> f32 {
    return f32(read_u8(base_off + y * w + x)) / 255.0;
}

fn read_rgba_u8_vec4(base_off: u32, x: u32, y: u32, w: u32) -> vec4<f32> {
    let off = base_off + (y * w + x) * 4u;
    let r = f32(read_u8(off)) / 255.0;
    let g = f32(read_u8(off + 1u)) / 255.0;
    let b = f32(read_u8(off + 2u)) / 255.0;
    let a = f32(read_u8(off + 3u)) / 255.0;
    return vec4<f32>(r, g, b, a);
}

fn sample_gray8_bilinear(base_off: u32, w: u32, h: u32, fx: f32, fy: f32) -> f32 {
    let cx = clamp(fx, 0.0, f32(w - 1u));
    let cy = clamp(fy, 0.0, f32(h - 1u));
    let x0 = u32(floor(cx));
    let y0 = u32(floor(cy));
    let x1 = min(x0 + 1u, w - 1u);
    let y1 = min(y0 + 1u, h - 1u);
    let tx = cx - f32(x0);
    let ty = cy - f32(y0);
    let v00 = read_gray_f32(base_off, x0, y0, w);
    let v10 = read_gray_f32(base_off, x1, y0, w);
    let v01 = read_gray_f32(base_off, x0, y1, w);
    let v11 = read_gray_f32(base_off, x1, y1, w);
    let top = v00 + (v10 - v00) * tx;
    let bot = v01 + (v11 - v01) * tx;
    return clamp(top + (bot - top) * ty, 0.0, 1.0);
}

@compute @workgroup_size(8, 8, 1)
fn cs_composite_rect_item(@builtin(global_invocation_id) gid: vec3<u32>) {
    let lx = gid.x;
    let ly = gid.y;
    if (lx >= TILE_SIDE || ly >= TILE_SIDE) {
        return;
    }
    let idx = item.tile_slot * TILE_PIXELS + ly * TILE_SIDE + lx;

    if (item.kind == RECT_KIND_SUMMARY_BOX) {
        var dst = layer_scratch[idx];
        let count = item.src_w;
        let word_base = item.rgba_byte_offset >> 2u;
        let px0 = f32(lx);
        let py0 = f32(ly);
        let px1 = px0 + 1.0;
        let py1 = py0 + 1.0;
        var touched = false;
        for (var i: u32 = 0u; i < count; i += 1u) {
            let b = word_base + i * 8u;
            let sx0 = bitcast<f32>(rect_words[b]);
            let sy0 = bitcast<f32>(rect_words[b + 1u]);
            let sx1 = bitcast<f32>(rect_words[b + 2u]);
            let sy1 = bitcast<f32>(rect_words[b + 3u]);
            let ox = clamp(min(sx1, px1) - max(sx0, px0), 0.0, 1.0);
            let oy = clamp(min(sy1, py1) - max(sy0, py0), 0.0, 1.0);
            let w = ox * oy;
            if (w <= 0.0) {
                continue;
            }
            let pr = bitcast<f32>(rect_words[b + 4u]);
            let pg = bitcast<f32>(rect_words[b + 5u]);
            let pb = bitcast<f32>(rect_words[b + 6u]);
            let pa = bitcast<f32>(rect_words[b + 7u]);
            let sa = clamp(pa * w, 0.0, 1.0);
            let inv = 1.0 - sa;
            dst = vec4<f32>(
                clamp(pr * w + dst.r * inv, 0.0, 1.0),
                clamp(pg * w + dst.g * inv, 0.0, 1.0),
                clamp(pb * w + dst.b * inv, 0.0, 1.0),
                clamp(sa + dst.a * inv, 0.0, 1.0),
            );
            touched = true;
        }
        if (touched) {
            layer_scratch[idx] = dst;
        }
        return;
    }

    if (lx < item.bounds.x || lx >= item.bounds.z || ly < item.bounds.y || ly >= item.bounds.w) {
        return;
    }
    if (item.src_w == 0u || item.src_h == 0u || item.size_x <= 0.0 || item.size_y <= 0.0) {
        return;
    }
    let u = (f32(lx) + 0.5 - item.start_x) / item.size_x;
    let v = (f32(ly) + 0.5 - item.start_y) / item.size_y;
    if (u < 0.0 || u >= 1.0 || v < 0.0 || v >= 1.0) {
        return;
    }
    let preserve_alpha = (item.flags & RECT_FLAG_PRESERVE_ALPHA) != 0u;
    var dst = layer_scratch[idx];

    if (item.kind == RECT_KIND_FILL) {
        let fx = u * f32(item.src_w) - 0.5;
        let fy = v * f32(item.src_h) - 0.5;
        let m = sample_gray8_bilinear(item.mask_byte_offset, item.src_w, item.src_h, fx, fy);
        let src_a = clamp(clamp(item.color.a, 0.0, 1.0) * m, 0.0, 1.0);
        if (src_a <= 0.0) {
            return;
        }
        let crgb = clamp(item.color.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
        let inv = 1.0 - src_a;
        if (preserve_alpha) {
            let dst_a = clamp(dst.a, 0.0, 1.0);
            if (dst_a <= 1e-6) {
                return;
            }
            dst = vec4<f32>(clamp((crgb * dst_a) * src_a + dst.rgb * inv, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
        } else {
            let a = clamp(src_a + dst.a * inv, 0.0, 1.0);
            dst = vec4<f32>(clamp(crgb * src_a + dst.rgb * inv, vec3<f32>(0.0), vec3<f32>(a)), a);
        }
        layer_scratch[idx] = dst;
        return;
    }

    if (item.kind == RECT_KIND_BLEND) {
        let fx = u * f32(item.src_w) - 0.5;
        let fy = v * f32(item.src_h) - 0.5;
        let cx = clamp(fx, 0.0, f32(item.src_w - 1u));
        let cy = clamp(fy, 0.0, f32(item.src_h - 1u));
        let x0 = u32(floor(cx));
        let y0 = u32(floor(cy));
        let x1 = min(x0 + 1u, item.src_w - 1u);
        let y1 = min(y0 + 1u, item.src_h - 1u);
        let tx = cx - f32(x0);
        let ty = cy - f32(y0);

        var xs = array<u32, 4>(x0, x1, x0, x1);
        var ys = array<u32, 4>(y0, y0, y1, y1);
        var ws = array<f32, 4>((1.0 - tx) * (1.0 - ty), tx * (1.0 - ty), (1.0 - tx) * ty, tx * ty);
        var sum_wm = 0.0;
        var acc = vec4<f32>(0.0);
        for (var ti: u32 = 0u; ti < 4u; ti += 1u) {
            let wt = ws[ti];
            if (wt <= 0.0) {
                continue;
            }
            let m = read_gray_f32(item.mask_byte_offset, xs[ti], ys[ti], item.src_w);
            let wm = wt * m;
            if (wm <= 0.0) {
                continue;
            }
            let raw = read_rgba_u8_vec4(item.rgba_byte_offset, xs[ti], ys[ti], item.src_w);
            let p = vec4<f32>(min(raw.rgb, vec3<f32>(raw.a)), raw.a);
            sum_wm += wm;
            acc += p * wm;
        }
        if (sum_wm <= 1e-6) {
            return;
        }
        let m = clamp(sum_wm, 0.0, 1.0);
        let inv_sum = 1.0 / sum_wm;
        let pa = clamp(acc.a * inv_sum, 0.0, 1.0);
        let prgb = clamp(acc.rgb * inv_sum, vec3<f32>(0.0), vec3<f32>(pa));
        let inv_m = 1.0 - m;
        if (preserve_alpha) {
            let dst_a = clamp(dst.a, 0.0, 1.0);
            if (dst_a <= 1e-6 || pa <= 1e-6) {
                return;
            }
            let srgb = clamp(prgb / pa, vec3<f32>(0.0), vec3<f32>(1.0));
            dst = vec4<f32>(clamp(dst.rgb * inv_m + (srgb * dst_a) * m, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
        } else {
            let a = clamp(dst.a * inv_m + pa * m, 0.0, 1.0);
            dst = vec4<f32>(clamp(dst.rgb * inv_m + prgb * m, vec3<f32>(0.0), vec3<f32>(a)), a);
        }
        layer_scratch[idx] = dst;
        return;
    }

    if (item.kind == RECT_KIND_MEDIA_NEAREST) {
        let is_premul = (item.flags & RECT_FLAG_PREMUL_SRC) != 0u;
        let is_bilinear = (item.flags & RECT_FLAG_BILINEAR_SRC) != 0u;
        var src: vec4<f32>;
        if (is_bilinear) {
            let fx = clamp(u * f32(item.src_w) - 0.5, 0.0, f32(item.src_w - 1u));
            let fy = clamp(v * f32(item.src_h) - 0.5, 0.0, f32(item.src_h - 1u));
            let x0 = u32(floor(fx));
            let y0 = u32(floor(fy));
            let x1 = min(x0 + 1u, item.src_w - 1u);
            let y1 = min(y0 + 1u, item.src_h - 1u);
            let tx = fx - f32(x0);
            let ty = fy - f32(y0);
            let c00 = read_rgba_u8_vec4(item.rgba_byte_offset, x0, y0, item.src_w);
            let c10 = read_rgba_u8_vec4(item.rgba_byte_offset, x1, y0, item.src_w);
            let c01 = read_rgba_u8_vec4(item.rgba_byte_offset, x0, y1, item.src_w);
            let c11 = read_rgba_u8_vec4(item.rgba_byte_offset, x1, y1, item.src_w);
            let top = c00 + (c10 - c00) * tx;
            let bot = c01 + (c11 - c01) * tx;
            src = top + (bot - top) * ty;
        } else {
            let sx = min(u32(floor(u * f32(item.src_w))), item.src_w - 1u);
            let sy = min(u32(floor(v * f32(item.src_h))), item.src_h - 1u);
            src = read_rgba_u8_vec4(item.rgba_byte_offset, sx, sy, item.src_w);
        }
        if (src.a <= 0.0) {
            return;
        }
        let inv = 1.0 - src.a;
        let src_premul_rgb = select(src.rgb * src.a, min(src.rgb, vec3<f32>(src.a)), is_premul);
        if (preserve_alpha) {
            let dst_a = clamp(dst.a, 0.0, 1.0);
            if (dst_a <= 1e-6) {
                return;
            }
            dst = vec4<f32>(clamp(src_premul_rgb * dst_a + dst.rgb * inv, vec3<f32>(0.0), vec3<f32>(dst_a)), dst_a);
        } else {
            let out_a = clamp(src.a + dst.a * inv, 0.0, 1.0);
            dst = vec4<f32>(clamp(src_premul_rgb + dst.rgb * inv, vec3<f32>(0.0), vec3<f32>(out_a)), out_a);
        }
        layer_scratch[idx] = dst;
    }
}
"#;

const WGSL_KERNEL_PACK_LAYER_TILE: &str = r#"
struct GpuTilePackParams {
    tile_slot: u32,
    out_rgba8_slot: u32,
    out_rgba16_slot: u32,
    flags_lod_layer: u32,
    base_wx: vec4<u32>,
    base_wy: vec4<u32>,
    nonempty_flag_idx: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

@group(0) @binding(0) var<uniform> pack: GpuTilePackParams;
@group(0) @binding(1) var<storage, read> layer_scratch: array<vec4<f32>>;
@group(0) @binding(2) var<storage, read_write> packed_rgba8: array<u32>;
@group(0) @binding(3) var<storage, read_write> packed_rgba16: array<u32>;
@group(0) @binding(4) var<storage, read_write> nonempty_flags: array<atomic<u32>>;

@compute @workgroup_size(8, 8, 1)
fn cs_pack_layer_tile(@builtin(global_invocation_id) gid: vec3<u32>) {
    let lx = gid.x;
    let ly = gid.y;
    if (lx >= TILE_SIDE || ly >= TILE_SIDE) {
        return;
    }
    let px_idx = ly * TILE_SIDE + lx;
    let px = layer_scratch[pack.tile_slot * TILE_PIXELS + px_idx];

    if (pack.out_rgba16_slot != GPU_NONE_INDEX) {
        let out16 = pack.out_rgba16_slot * TILE_RGBA16_U32S + px_idx * 2u;
        let af = clamp(px.a, 0.0, 1.0);
        let a16 = u32(round_half_up(af * 65535.0));
        if (af <= 0.0 || a16 == 0u) {
            packed_rgba16[out16] = 0u;
            packed_rgba16[out16 + 1u] = 0u;
        } else {
            let r16 = min(u32(round_half_up(clamp(px.r, 0.0, 1.0) * 65535.0)), a16);
            let g16 = min(u32(round_half_up(clamp(px.g, 0.0, 1.0) * 65535.0)), a16);
            let b16 = min(u32(round_half_up(clamp(px.b, 0.0, 1.0) * 65535.0)), a16);
            packed_rgba16[out16] = r16 | (g16 << 16u);
            packed_rgba16[out16 + 1u] = b16 | (a16 << 16u);
        }
    }

    if (pack.out_rgba8_slot != GPU_NONE_INDEX) {
        let aliased = (pack.flags_lod_layer & 1u) != 0u;
        let lod = (pack.flags_lod_layer >> 8u) & 0xFFu;
        let layer = (pack.flags_lod_layer >> 16u) & 0xFFu;
        var d = 0.0;
        if (!aliased && px.a > 0.0) {
            d = (world_layer_dither_noise(pack.base_wx, pack.base_wy, lx, ly, lod, layer) - 0.5) / 255.0;
        }
        let packed = pack_premul_rgba8_u32(px, d);
        let out8 = pack.out_rgba8_slot * ALIGNED_TILE_RGBA8_U32S + ly * ALIGNED_ROW_U32S + lx;
        packed_rgba8[out8] = packed;
        if (packed != 0u && pack.nonempty_flag_idx != GPU_NONE_INDEX) {
            atomicOr(&nonempty_flags[pack.nonempty_flag_idx], 1u);
        }
    }
}
"#;

const WGSL_KERNEL_LIVE_STAMP: &str = r#"
@group(0) @binding(2) var<storage, read_write> live_accum: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read_write> live_col: array<vec4<f32>>;

@group(1) @binding(1) var<storage, read> dabs: array<GpuDab>;

var<workgroup> wg_dabs: array<GpuDab, 32>;
var<workgroup> wg_hit_mask: atomic<u32>;

@compute @workgroup_size(8, 8, 1)
fn cs_live_stamp_committed(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) tid: u32,
    @builtin(global_invocation_id) gid: vec3<u32>,
) {
    let lx = gid.x;
    let ly = gid.y;
    let in_tile = (lx < TILE_SIDE) && (ly < TILE_SIDE);
    let wg_x0 = wid.x * 8u;
    let wg_y0 = wid.y * 8u;
    let wg_x1 = wg_x0 + 8u;
    let wg_y1 = wg_y0 + 8u;

    let per_dab_col = (stroke.flags & STROKE_FLAG_PER_DAB_COLOR) != 0u;
    let idx = stroke.tile_slot * TILE_PIXELS + ly * TILE_SIDE + lx;

    var acc = AccumRegs(0.0, 0.0, 0.0, vec4<f32>(0.0));
    if (in_tile) {
        let prev = live_accum[idx];
        acc.cov = prev.x;
        acc.depth = prev.y;
        acc.dual = prev.z;
        if (per_dab_col) {
            acc.col = live_col[idx];
        }
    }

    let total_dabs = stroke.dab_count;
    for (var chunk_base: u32 = 0u; chunk_base < total_dabs; chunk_base += 32u) {
        if (tid == 0u) {
            atomicStore(&wg_hit_mask, 0u);
        }
        workgroupBarrier();

        if (tid < 32u) {
            let di = chunk_base + tid;
            if (di < total_dabs) {
                let d = dabs[stroke.dab_start + di];
                wg_dabs[tid] = d;
                let dx0 = d.x0_x1 & 0xFFFFu;
                let dx1 = d.x0_x1 >> 16u;
                let dy0 = d.y0_y1 & 0xFFFFu;
                let dy1 = d.y0_y1 >> 16u;
                if (dx0 < wg_x1 && dx1 > wg_x0 && dy0 < wg_y1 && dy1 > wg_y0) {
                    atomicOr(&wg_hit_mask, 1u << tid);
                }
            }
        }
        workgroupBarrier();

        var mask = atomicLoad(&wg_hit_mask);
        if (in_tile) {
            while (mask != 0u) {
                let d_idx = countTrailingZeros(mask);
                mask = mask & (mask - 1u);
                acc = accumulate_one_dab(acc, wg_dabs[d_idx], lx, ly);
            }
        }
        workgroupBarrier();
    }

    if (in_tile) {
        live_accum[idx] = vec4<f32>(acc.cov, acc.depth, acc.dual, 0.0);
        if (per_dab_col) {
            live_col[idx] = acc.col;
        }
    }
}
"#;

const WGSL_KERNEL_LIVE_FINALIZE: &str = r#"
const LIVE_BASE_EMPTY: u32 = 0u;
const LIVE_BASE_EXACT_SLOT: u32 = 1u;
const LIVE_BASE_COARSE_BILINEAR: u32 = 2u;
const LIVE_BASE_COARSE_NEAREST: u32 = 3u;

struct GpuLiveCompositeParams {
    base_mode: u32,
    base_slice: u32,
    base_origin_x: u32,
    base_origin_y: u32,

    base_sub_px: vec4<f32>,

    live_accum_slot: u32,
    out_rgba8_slot: u32,
    flags_lod_layer: u32,
    _pad: u32,

    base_wx: vec4<u32>,
    base_wy: vec4<u32>,
}

@group(0) @binding(2) var<storage, read> live_accum: array<vec4<f32>>;
@group(0) @binding(3) var<storage, read> live_col: array<vec4<f32>>;

@group(1) @binding(1) var<uniform> comp: GpuLiveCompositeParams;
@group(1) @binding(2) var<storage, read> tail_dabs: array<GpuDab>;
@group(1) @binding(3) var atlas_tex: texture_2d_array<f32>;
@group(1) @binding(4) var<storage, read_write> packed_rgba8: array<u32>;

var<workgroup> wg_dabs: array<GpuDab, 32>;
var<workgroup> wg_hit_mask: atomic<u32>;

fn sample_atlas_base(lx: u32, ly: u32) -> vec4<f32> {
    if (comp.base_mode == LIVE_BASE_EMPTY) {
        return vec4<f32>(0.0);
    }
    let slice = i32(comp.base_slice);
    let ox = i32(comp.base_origin_x);
    let oy = i32(comp.base_origin_y);
    if (comp.base_mode == LIVE_BASE_EXACT_SLOT) {
        return textureLoad(atlas_tex, vec2<i32>(ox + i32(lx), oy + i32(ly)), slice, 0);
    }
    let tx_u = (f32(lx) + 0.5) / f32(TILE_SIDE);
    let ty_v = (f32(ly) + 0.5) / f32(TILE_SIDE);
    let sx = mix(comp.base_sub_px.x, comp.base_sub_px.z, tx_u);
    let sy = mix(comp.base_sub_px.y, comp.base_sub_px.w, ty_v);
    if (comp.base_mode == LIVE_BASE_COARSE_NEAREST) {
        let px = clamp(i32(floor(sx)), 0, i32(TILE_SIDE) - 1);
        let py = clamp(i32(floor(sy)), 0, i32(TILE_SIDE) - 1);
        return textureLoad(atlas_tex, vec2<i32>(ox + px, oy + py), slice, 0);
    }
    let fx = clamp(sx - 0.5, 0.0, f32(TILE_SIDE - 1u));
    let fy = clamp(sy - 0.5, 0.0, f32(TILE_SIDE - 1u));
    let x0 = i32(floor(fx));
    let y0 = i32(floor(fy));
    let x1 = min(x0 + 1, i32(TILE_SIDE) - 1);
    let y1 = min(y0 + 1, i32(TILE_SIDE) - 1);
    let wx = fx - f32(x0);
    let wy = fy - f32(y0);
    let c00 = textureLoad(atlas_tex, vec2<i32>(ox + x0, oy + y0), slice, 0);
    let c10 = textureLoad(atlas_tex, vec2<i32>(ox + x1, oy + y0), slice, 0);
    let c01 = textureLoad(atlas_tex, vec2<i32>(ox + x0, oy + y1), slice, 0);
    let c11 = textureLoad(atlas_tex, vec2<i32>(ox + x1, oy + y1), slice, 0);
    let top = c00 + (c10 - c00) * wx;
    let bot = c01 + (c11 - c01) * wx;
    return top + (bot - top) * wy;
}

@compute @workgroup_size(8, 8, 1)
fn cs_live_finalize_and_composite(
    @builtin(workgroup_id) wid: vec3<u32>,
    @builtin(local_invocation_index) tid: u32,
    @builtin(global_invocation_id) gid: vec3<u32>,
) {
    let lx = gid.x;
    let ly = gid.y;
    let in_tile = (lx < TILE_SIDE) && (ly < TILE_SIDE);
    let wg_x0 = wid.x * 8u;
    let wg_y0 = wid.y * 8u;
    let wg_x1 = wg_x0 + 8u;
    let wg_y1 = wg_y0 + 8u;

    let per_dab_col = (stroke.flags & STROKE_FLAG_PER_DAB_COLOR) != 0u;
    var acc = AccumRegs(0.0, 0.0, 0.0, vec4<f32>(0.0));
    if (in_tile && comp.live_accum_slot != GPU_NONE_INDEX) {
        let a_idx = comp.live_accum_slot * TILE_PIXELS + ly * TILE_SIDE + lx;
        let prev = live_accum[a_idx];
        acc.cov = prev.x;
        acc.depth = prev.y;
        acc.dual = prev.z;
        if (per_dab_col) {
            acc.col = live_col[a_idx];
        }
    }

    let total_tail = stroke.dab_count;
    for (var chunk_base: u32 = 0u; chunk_base < total_tail; chunk_base += 32u) {
        if (tid == 0u) {
            atomicStore(&wg_hit_mask, 0u);
        }
        workgroupBarrier();

        if (tid < 32u) {
            let di = chunk_base + tid;
            if (di < total_tail) {
                let d = tail_dabs[stroke.dab_start + di];
                wg_dabs[tid] = d;
                let dx0 = d.x0_x1 & 0xFFFFu;
                let dx1 = d.x0_x1 >> 16u;
                let dy0 = d.y0_y1 & 0xFFFFu;
                let dy1 = d.y0_y1 >> 16u;
                if (dx0 < wg_x1 && dx1 > wg_x0 && dy0 < wg_y1 && dy1 > wg_y0) {
                    atomicOr(&wg_hit_mask, 1u << tid);
                }
            }
        }
        workgroupBarrier();

        var mask = atomicLoad(&wg_hit_mask);
        if (in_tile) {
            while (mask != 0u) {
                let d_idx = countTrailingZeros(mask);
                mask = mask & (mask - 1u);
                acc = accumulate_one_dab(acc, wg_dabs[d_idx], lx, ly);
            }
        }
        workgroupBarrier();
    }

    if (!in_tile) {
        return;
    }

    let base = sample_atlas_base(lx, ly);
    var out_px = base;
    var wrote = false;

    if (acc.cov > 0.0) {
        var m = acc.cov;
        if ((stroke.flags & STROKE_FLAG_WET_EDGES) != 0u) {
            m = acc.cov * wet_factor(1.0 - acc.depth);
        }
        if ((stroke.flags & STROKE_FLAG_HAS_DUAL) != 0u) {
            m = mask_combine(stroke.dual_mode, m, acc.dual, 1.0);
        }
        if ((stroke.flags & STROKE_FLAG_HAS_STROKE_TEX) != 0u) {
            let t = sample_pattern(stroke.tex_meta_idx, lx, ly);
            m = texture_combine(stroke.tex_mode, m, t, stroke.tex_depth);
        }
        var k = clamp(m * stroke.opacity, 0.0, 1.0);
        if (k > 0.0 && (stroke.flags & STROKE_FLAG_DISSOLVE) != 0u) {
            let hx = hash_cell(stroke.hx0, stroke.fx0, lx, stroke.dbx);
            let hy = hash_cell(stroke.hy0, stroke.fy0, ly, stroke.dby);
            k = select(0.0, 1.0, hash2(hx, hy, vec2<u32>(stroke.seed_lo, stroke.seed_hi)) < k);
        }
        if (k > 0.0) {
            var src_straight = stroke.color;
            if (per_dab_col) {
                src_straight = clamp(acc.col / acc.cov, vec4<f32>(0.0), vec4<f32>(1.0));
            }
            out_px = composite_brush_pixel(base, src_straight, k, stroke.flags, stroke.blend_mode);
            wrote = true;
        }
    }

    let aliased = (comp.flags_lod_layer & 1u) != 0u;
    let lod = (comp.flags_lod_layer >> 8u) & 0xFFu;
    let layer = (comp.flags_lod_layer >> 16u) & 0xFFu;
    var d = 0.0;
    if (wrote && !aliased && out_px.a > 0.0) {
        d = (world_layer_dither_noise(comp.base_wx, comp.base_wy, lx, ly, lod, layer) - 0.5) / 255.0;
    }
    let out8 = comp.out_rgba8_slot * ALIGNED_TILE_RGBA8_U32S + ly * ALIGNED_ROW_U32S + lx;
    packed_rgba8[out8] = pack_premul_rgba8_u32(out_px, d);
}
"#;

// ---------------------------------------------------------------------------
// Headless `wgpu` Compute Parity & Correctness Unit Tests
// ---------------------------------------------------------------------------

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use photocraft_engine::scene::spatial::TileKey;
    use photocraft_engine::world_brush::world_layer_dither_noise;
    use photocraft_engine::world_tiles::compose::{pack_f32_to_rgba16, unpack_rgba16_to_f32};
    use photocraft_paint::procedural::{bristle_tip, rake_tip};
    use photocraft_paint::render::{mask_combine, texture_combine};
    use photocraft_paint::rng::{hash2, mix64};
    use photocraft_paint::tile::{Mips, PatternImage};
    use photocraft_paint::tip_shape;

    const TEST_NOISE_SALT: u64 = 0x006E_6F69_7365;

    fn readback_buffer_bytes(device: &wgpu::Device, queue: &wgpu::Queue, health: &photocraft_gpu::DeviceHealth, src: &wgpu::Buffer, size: u64) -> Vec<u8> {
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("brush shader test readback"),
            size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_buffer(src, 0, &staging, 0, size);
        queue.submit([enc.finish()]);
        let map_ok = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let map_ok_cb = std::sync::Arc::clone(&map_ok);
        staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            map_ok_cb.store(r.is_ok(), std::sync::atomic::Ordering::Release);
        });
        assert!(health.wait(device, None), "{:?}", health.fault());
        assert!(map_ok.load(std::sync::atomic::Ordering::Acquire), "map_async failed");
        let view = staging.slice(..).get_mapped_range().unwrap();
        view.to_vec()
    }

    fn readback_rgba8_tile(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        health: &photocraft_gpu::DeviceHealth,
        scratch: &GpuTileScratchPool,
        slot: u32,
    ) -> Vec<[u8; 4]> {
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("brush shader rgba8 readback"),
            size: u64::from(ALIGNED_TILE_RGBA8_U32S) * 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_buffer(&scratch.packed_rgba8, scratch.rgba8_slot_byte_offset(slot), &staging, 0, u64::from(ALIGNED_TILE_RGBA8_U32S) * 4);
        queue.submit([enc.finish()]);
        let map_ok = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let map_ok_cb = std::sync::Arc::clone(&map_ok);
        staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            map_ok_cb.store(r.is_ok(), std::sync::atomic::Ordering::Release);
        });
        assert!(health.wait(device, None), "{:?}", health.fault());
        assert!(map_ok.load(std::sync::atomic::Ordering::Acquire), "map_async failed");
        let view = staging.slice(..).get_mapped_range().unwrap();
        let mut out = Vec::with_capacity(TILE_PIXELS as usize);
        for ly in 0..TILE_SIDE as usize {
            let row_off = ly * (ALIGNED_ROW_U32S as usize) * 4;
            for lx in 0..TILE_SIDE as usize {
                let off = row_off + lx * 4;
                out.push([view[off], view[off + 1], view[off + 2], view[off + 3]]);
            }
        }
        out
    }

    fn readback_f32_tile(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        health: &photocraft_gpu::DeviceHealth,
        scratch: &GpuTileScratchPool,
        slot: u32,
    ) -> Vec<[f32; 4]> {
        let bytes_per_tile = u64::from(TILE_PIXELS) * 16;
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("brush shader f32 readback"),
            size: bytes_per_tile,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_buffer(&scratch.layer_scratch, u64::from(slot) * bytes_per_tile, &staging, 0, bytes_per_tile);
        queue.submit([enc.finish()]);
        let map_ok = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let map_ok_cb = std::sync::Arc::clone(&map_ok);
        staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            map_ok_cb.store(r.is_ok(), std::sync::atomic::Ordering::Release);
        });
        assert!(health.wait(device, None), "{:?}", health.fault());
        assert!(map_ok.load(std::sync::atomic::Ordering::Acquire), "map_async failed");
        let view = staging.slice(..).get_mapped_range().unwrap();
        let mut out = Vec::with_capacity(TILE_PIXELS as usize);
        for chunk in view.chunks_exact(16) {
            out.push([
                f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                f32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
                f32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]),
            ]);
        }
        out
    }

    fn scaled_profile_cpu(radius: f32, hardness: f32) -> (f32, f32, f32) {
        let (core, shoulder) = tip_shape(radius, hardness);
        (core, shoulder, core + 2.6 * shoulder)
    }

    fn soft_exp_cpu(u: f32) -> f32 {
        let mut g = (1.0 - u / 64.0).clamp(0.0, 1.0);
        for _ in 0..6 {
            g *= g;
        }
        g
    }

    fn make_round_dab(cx: f32, cy: f32, radius: f32, hardness: f32, alpha: f32, opacity: f32, color: [f32; 4], extra_flags: u32) -> GpuDab {
        let (core, shoulder, reach) = scaled_profile_cpu(radius, hardness);
        let reach_limit = reach + 1.0;
        let x0 = ((cx - reach_limit).floor().clamp(0.0, TILE_SIDE as f32)) as u16;
        let x1 = ((cx + reach_limit).ceil().clamp(0.0, TILE_SIDE as f32)) as u16;
        let y0 = ((cy - reach_limit).floor().clamp(0.0, TILE_SIDE as f32)) as u16;
        let y1 = ((cy + reach_limit).ceil().clamp(0.0, TILE_SIDE as f32)) as u16;
        let (x0_x1, y0_y1) = GpuDab::pack_bounds(x0, x1, y0, y1);
        let small_flag = if radius < 3.0 { DAB_FLAG_SMALL_SSAA } else { 0 };
        GpuDab {
            x0_x1,
            y0_y1,
            flags: extra_flags | small_flag,
            tip_meta_idx: GPU_NONE_INDEX,
            u0: 0.5 - cx,
            v0: -(0.5 - cy),
            du_dx: 1.0,
            dv_dx: 0.0,
            du_dy: 0.0,
            dv_dy: -1.0,
            alpha,
            opacity,
            p0: core,
            p1: shoulder,
            p2: if small_flag != 0 { reach + 1.0 } else { reach_limit },
            p3: 1.0,
            color,
            depth_param: 0.75,
            inv_rm: 1.0 / radius.max(0.5),
            aux0: 0.0,
            aux1: 0.0,
        }
    }

    fn make_sampled_dab(
        cx: f32,
        cy: f32,
        radius: f32,
        tw: f32,
        th: f32,
        tip_meta_idx: u32,
        alpha: f32,
        opacity: f32,
        color: [f32; 4],
        extra_flags: u32,
    ) -> GpuDab {
        let inv_scale = tw.max(th) / (2.0 * radius);
        let reach = radius * std::f32::consts::SQRT_2 + 2.0;
        let x0 = ((cx - reach).floor().clamp(0.0, TILE_SIDE as f32)) as u16;
        let x1 = ((cx + reach).ceil().clamp(0.0, TILE_SIDE as f32)) as u16;
        let y0 = ((cy - reach).floor().clamp(0.0, TILE_SIDE as f32)) as u16;
        let y1 = ((cy + reach).ceil().clamp(0.0, TILE_SIDE as f32)) as u16;
        let (x0_x1, y0_y1) = GpuDab::pack_bounds(x0, x1, y0, y1);
        GpuDab {
            x0_x1,
            y0_y1,
            flags: DAB_FLAG_SAMPLED | extra_flags,
            tip_meta_idx,
            u0: (0.5 - cx) * inv_scale + tw * 0.5,
            v0: (0.5 - cy) * inv_scale + th * 0.5,
            du_dx: inv_scale,
            dv_dx: 0.0,
            du_dy: 0.0,
            dv_dy: inv_scale,
            alpha,
            opacity,
            p0: tw,
            p1: th,
            p2: 0.0,
            p3: 0.0,
            color,
            depth_param: 0.8,
            inv_rm: 1.0 / radius.max(0.5),
            aux0: 0.0,
            aux1: 0.0,
        }
    }

    fn max_rgba8_diff(a: &[[u8; 4]], b: &[[u8; 4]]) -> u8 {
        assert_eq!(a.len(), b.len());
        let mut m = 0u8;
        for (pa, pb) in a.iter().zip(b) {
            for c in 0..4 {
                m = m.max(pa[c].abs_diff(pb[c]));
            }
        }
        m
    }

    #[test]
    fn pod_byte_sizes_match_wgsl_std430() {
        let mut dab_bytes = Vec::new();
        GpuDab::default().write_le_bytes(&mut dab_bytes);
        assert_eq!(dab_bytes.len(), GPU_DAB_BYTES);
        assert_eq!(GpuStrokeParams::default().to_le_bytes().len(), GPU_STROKE_PARAMS_BYTES);
        assert_eq!(GpuClearUnpackParams::default().to_le_bytes().len(), GPU_CLEAR_UNPACK_BYTES);
        assert_eq!(GpuCapsuleParams::default().to_le_bytes().len(), GPU_CAPSULE_PARAMS_BYTES);
        assert_eq!(GpuRectItemParams::default().to_le_bytes().len(), GPU_RECT_ITEM_PARAMS_BYTES);
        assert_eq!(GpuTilePackParams::default().to_le_bytes().len(), GPU_TILE_PACK_PARAMS_BYTES);
        assert_eq!(GpuLiveCompositeParams::default().to_le_bytes().len(), GPU_LIVE_COMPOSITE_PARAMS_BYTES);
    }

    #[test]
    fn device_type_cpu_disables_gpu_brush_capabilities() {
        let limits = wgpu::Limits::default();
        assert!(
            !GpuBrushCapabilities::detect_from_limits(&limits, wgpu::DeviceType::Cpu).supported,
            "software adapters (DeviceType::Cpu / WARP / llvmpipe) must disable GpuBrushCapabilities"
        );
        assert!(GpuBrushCapabilities::detect_from_limits(&limits, wgpu::DeviceType::DiscreteGpu).supported);
        assert!(GpuBrushCapabilities::detect_from_limits(&limits, wgpu::DeviceType::IntegratedGpu).supported);
        assert!(GpuBrushCapabilities::detect_from_limits(&limits, wgpu::DeviceType::VirtualGpu).supported);

        // Also verify `detect(device, &adapter_info)` respects `adapter_info.device_type == Cpu`.
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let mut cpu_info = rs.adapter.get_info();
        cpu_info.device_type = wgpu::DeviceType::Cpu;
        assert!(!GpuBrushCapabilities::detect(&rs.device, &cpu_info).supported);
    }

    #[test]
    fn pipelines_compile_cleanly_on_headless_wgpu() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let info = rs.adapter.get_info();
        let errs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let errs_cb = std::sync::Arc::clone(&errs);
        rs.device.on_uncaptured_error(std::sync::Arc::new(move |e: wgpu::Error| {
            errs_cb.lock().unwrap().push(e.to_string());
        }));
        let caps = GpuBrushCapabilities::detect(&rs.device, &info);
        if info.device_type != wgpu::DeviceType::Cpu {
            assert!(caps.supported, "Expected compute support on hardware test adapter: {caps:?}");
        }

        let t0 = std::time::Instant::now();
        let pipes = GpuBrushPipelines::new(&rs.device);
        let init_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(pipes.compiled_pipeline_count(), 0, "GpuBrushPipelines::new must compile 0 shaders eagerly");
        assert!(pipes.uniform_align() >= 256);

        let t_fast = std::time::Instant::now();
        pipes.compile_fast_path_for_test(&rs.device);
        let fast_ms = t_fast.elapsed().as_secs_f64() * 1000.0;
        assert!(!pipes.has_raster_stroke_blend_compiled(), "fast-path compile must not compile extended raster blend");
        assert!(!pipes.has_live_finalize_blend_compiled(), "fast-path compile must not compile extended live blend");

        let t_all = std::time::Instant::now();
        pipes.compile_all_for_test(&rs.device);
        let ext_ms = t_all.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(pipes.compiled_pipeline_count(), 9);
        eprintln!(
            "brush_shader compile ({:?}/{:?}): init={init_ms:.2}ms fast7={fast_ms:.1}ms ext2={ext_ms:.1}ms total={:.1}ms",
            info.backend,
            info.device_type,
            t0.elapsed().as_secs_f64() * 1000.0
        );

        let scratch = GpuTileScratchPool::new(&rs.device, false);
        assert_eq!(scratch.slot_count(), SCRATCH_SLOTS_DESKTOP);
        assert_eq!(scratch.rgba16_slot_count(), RGBA16_SLOTS_DESKTOP);
        assert_eq!(scratch.rgba16_slot_byte_offset(1), u64::from(TILE_RGBA16_U32S) * 4);
        assert!(scratch.vram_bytes() > 0);

        // Verify BrushBlendMode / BrushMaskMode mappings stay 1:1 with ColorBlendMode / PaintMaskMode.
        assert_eq!(brush_blend_mode_to_u32(BrushBlendMode::Normal), 0);
        assert_eq!(brush_blend_mode_to_u32(BrushBlendMode::PaintNetColorDodge), 32);
        assert_eq!(brush_mask_mode_to_u32(BrushMaskMode::Multiply), 0);
        assert_eq!(brush_mask_mode_to_u32(BrushMaskMode::Height), 9);

        // Verify fast-path vs extended-blend routing predicate.
        let base_s = GpuStrokeParams::default();
        assert!(!stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 0, ..base_s }));
        assert!(!stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 1, ..base_s }));
        assert!(!stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 3, flags: STROKE_FLAG_ERASE, ..base_s }));
        assert!(!stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 3, flags: STROKE_FLAG_BEHIND, ..base_s }));
        assert!(!stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 0, flags: STROKE_FLAG_PRESERVE_ALPHA, ..base_s }));
        assert!(stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 3, ..base_s }));
        assert!(stroke_needs_extended_blend(&GpuStrokeParams { blend_mode: 26, flags: STROKE_FLAG_PRESERVE_ALPHA, ..base_s }));

        rs.queue.submit([]);
        let _ = rs.device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });
        let captured = errs.lock().unwrap().clone();
        assert!(captured.is_empty(), "wgpu validation errors:\n{}", captured.join("\n---\n"));
    }

    #[test]
    fn fast_path_skips_extended_blend_compile_and_extended_modes_compile_lazily() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let assets = GpuBrushAssetPool::new(&rs.device, true);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 1, 1);

        let d_round = make_round_dab(32.0, 32.0, 12.0, 0.8, 0.9, 1.0, [0.85, 0.25, 0.15, 1.0], 0);
        let normal_stroke = GpuStrokeParams {
            tile_slot: 0,
            dab_start: 0,
            dab_count: 1,
            flags: STROKE_FLAG_ALIASED,
            blend_mode: brush_blend_mode_to_u32(BrushBlendMode::Normal),
            tex_meta_idx: GPU_NONE_INDEX,
            color: [0.85, 0.25, 0.15, 1.0],
            opacity: 0.9,
            dbx: 1.0,
            dby: 1.0,
            ..Default::default()
        };
        let behind_stroke = GpuStrokeParams { flags: STROKE_FLAG_BEHIND | STROKE_FLAG_ALIASED, ..normal_stroke };
        let erase_stroke = GpuStrokeParams { flags: STROKE_FLAG_ERASE | STROKE_FLAG_ALIASED, ..normal_stroke };

        let mut enc = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &scratch.layer_scratch,
                &scratch.dummy_storage,
                &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 }],
            )
            .unwrap();
        pipes.encode_raster_strokes(&rs.device, &mut enc, &assets, &scratch, &[normal_stroke, behind_stroke, erase_stroke], &[d_round]).unwrap();
        rs.queue.submit([enc.finish()]);
        assert!(health.wait(&rs.device, None), "{:?}", health.fault());
        assert!(!pipes.has_raster_stroke_blend_compiled(), "Normal/Behind/Erase must stay on fast pipeline and never compile extended blend");

        // Now dispatch Multiply + ColorDodge + Luminosity -> lazily compiles extended blend pipeline!
        let mul_stroke = GpuStrokeParams { blend_mode: brush_blend_mode_to_u32(BrushBlendMode::Multiply), ..normal_stroke };
        let dodge_stroke = GpuStrokeParams { blend_mode: brush_blend_mode_to_u32(BrushBlendMode::ColorDodge), ..normal_stroke };
        let lum_stroke = GpuStrokeParams { blend_mode: brush_blend_mode_to_u32(BrushBlendMode::Luminosity), ..normal_stroke };
        let mut enc2 = rs.device.create_command_encoder(&Default::default());
        pipes.encode_raster_strokes(&rs.device, &mut enc2, &assets, &scratch, &[normal_stroke, mul_stroke, dodge_stroke, lum_stroke], &[d_round]).unwrap();
        rs.queue.submit([enc2.finish()]);
        assert!(health.wait(&rs.device, None), "{:?}", health.fault());
        assert!(pipes.has_raster_stroke_blend_compiled(), "extended blend modes must lazily compile extended pipeline");
    }

    #[test]
    fn wgsl_mix64_hash2_and_i128_world_dither_are_bit_exact() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        // Build a tiny test compute shader reusing WGSL_TILE_CONSTS + WGSL_RNG_64 + WGSL_PACK_HELPERS
        // verbatim to verify mix64, hash2, and world_layer_dither_noise across negative and +/-10^20 i128 world coordinates.
        let test_wgsl = format!(
            r#"{WGSL_TILE_CONSTS}
{WGSL_RNG_64}
{WGSL_PACK_HELPERS}
struct CaseIn {{
    x: i32,
    y: i32,
    salt_lo: u32,
    salt_hi: u32,
    wx: vec4<u32>,
    wy: vec4<u32>,
    lx: u32,
    ly: u32,
    lod: u32,
    layer: u32,
}}
struct CaseOut {{
    mix_lo: u32,
    mix_hi: u32,
    hash2_bits: u32,
    dither_bits: u32,
}}
@group(0) @binding(0) var<storage, read> inputs: array<CaseIn>;
@group(0) @binding(1) var<storage, read_write> outputs: array<CaseOut>;
@compute @workgroup_size(1, 1, 1)
fn cs_test_rng(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let i = gid.x;
    let c = inputs[i];
    let m = mix64(vec2<u32>(c.salt_lo, c.salt_hi));
    let h = hash2(c.x, c.y, vec2<u32>(c.salt_lo, c.salt_hi));
    let d = world_layer_dither_noise(c.wx, c.wy, c.lx, c.ly, c.lod, c.layer);
    outputs[i] = CaseOut(m.x, m.y, bitcast<u32>(h), bitcast<u32>(d));
}}
"#
        );

        let bgl = rs.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rng test bgl"),
            entries: &[storage_entry(0, true), storage_entry(1, false)],
        });
        let pipe = build_compute_pipeline(&rs.device, "rng test pipe", &[Some(&bgl)], &test_wgsl, "cs_test_rng");

        let cases: Vec<(i32, i32, u64, i128, i128, u32, u32, u8, u8)> = vec![
            (0, 0, 0, 0, 0, 0, 0, 0, 0),
            (-1, -1, TEST_NOISE_SALT, -1, -1, 0, 0, 0, 0),
            (-260, 12345, 0x1234_5678_9ABC_DEF0, -260, 512, 137, 259, 4, 3),
            (i32::MIN, i32::MAX, u64::MAX, -100_000_000_000_000_000_000i128, 100_000_000_000_000_000_000i128, 259, 259, 48, 7),
            (42, -99999, 0xDEAD_BEEF_CAFE_BABE, i128::MIN + 10, i128::MAX - 300, 12, 250, 97, 5),
            (17, 29, 7, -1_000_000_000_000_000_000_000_000i128, -999_999_999_999_999_999i128, 255, 1, 12, 2),
        ];

        let mut in_bytes = Vec::with_capacity(cases.len() * 64);
        for &(x, y, salt, wx, wy, lx, ly, lod, layer) in &cases {
            in_bytes.extend_from_slice(&x.to_le_bytes());
            in_bytes.extend_from_slice(&y.to_le_bytes());
            in_bytes.extend_from_slice(&(salt as u32).to_le_bytes());
            in_bytes.extend_from_slice(&((salt >> 32) as u32).to_le_bytes());
            for w in i128_to_u32x4(wx) {
                in_bytes.extend_from_slice(&w.to_le_bytes());
            }
            for w in i128_to_u32x4(wy) {
                in_bytes.extend_from_slice(&w.to_le_bytes());
            }
            in_bytes.extend_from_slice(&lx.to_le_bytes());
            in_bytes.extend_from_slice(&ly.to_le_bytes());
            in_bytes.extend_from_slice(&u32::from(lod).to_le_bytes());
            in_bytes.extend_from_slice(&u32::from(layer).to_le_bytes());
        }
        let in_buf = upload_storage_buffer(&rs.device, "rng test in", &in_bytes).unwrap();
        let out_size = (cases.len() * 16) as u64;
        let out_buf = rs.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rng test out"),
            size: out_size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let bg = rs.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rng test bg"),
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: in_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: out_buf.as_entire_binding() },
            ],
        });
        let mut enc = rs.device.create_command_encoder(&Default::default());
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor { label: Some("rng test pass"), timestamp_writes: None });
            pass.set_pipeline(&pipe);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(cases.len() as u32, 1, 1);
        }
        rs.queue.submit([enc.finish()]);
        let raw = readback_buffer_bytes(&rs.device, &rs.queue, &health, &out_buf, out_size);
        for (i, &(x, y, salt, wx, wy, lx, ly, lod, layer)) in cases.iter().enumerate() {
            let off = i * 16;
            let gpu_mix_lo = u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
            let gpu_mix_hi = u32::from_le_bytes([raw[off + 4], raw[off + 5], raw[off + 6], raw[off + 7]]);
            let gpu_mix = u64::from(gpu_mix_lo) | (u64::from(gpu_mix_hi) << 32);
            let gpu_h2 = f32::from_bits(u32::from_le_bytes([raw[off + 8], raw[off + 9], raw[off + 10], raw[off + 11]]));
            let gpu_dither = f32::from_bits(u32::from_le_bytes([raw[off + 12], raw[off + 13], raw[off + 14], raw[off + 15]]));

            let cpu_mix = mix64(salt);
            let cpu_h2 = hash2(x, y, salt);
            let cpu_dither = world_layer_dither_noise(wx.wrapping_add(i128::from(lx)), wy.wrapping_add(i128::from(ly)), lod, layer);
            assert_eq!(gpu_mix, cpu_mix, "case {i} mix64 mismatch");
            assert_eq!(gpu_h2.to_bits(), cpu_h2.to_bits(), "case {i} hash2 mismatch: gpu={gpu_h2} cpu={cpu_h2}");
            assert_eq!(gpu_dither.to_bits(), cpu_dither.to_bits(), "case {i} dither mismatch: gpu={gpu_dither} cpu={cpu_dither}");
        }
    }

    #[test]
    fn rgba16_unpack_and_pack_round_trip_is_bit_exact() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 1, 1);

        let mut src_f32 = vec![[0.0f32; 4]; TILE_PIXELS as usize];
        for (i, px) in src_f32.iter_mut().enumerate() {
            let x = (i % TILE_SIDE as usize) as f32 / (TILE_SIDE as f32);
            let y = (i / TILE_SIDE as usize) as f32 / (TILE_SIDE as f32);
            let a = if i % 17 == 0 { 0.0 } else { (x * 0.7 + y * 0.3).clamp(0.0, 1.0) };
            *px = [(x * a).clamp(0.0, a), (y * a).clamp(0.0, a), ((1.0 - x) * a).clamp(0.0, a), a];
        }
        let cpu_u16 = pack_f32_to_rgba16(&src_f32);
        let mut cpu_roundtrip_f32 = vec![[0.0f32; 4]; TILE_PIXELS as usize];
        unpack_rgba16_to_f32(&cpu_u16, &mut cpu_roundtrip_f32);

        let mut src_u16_bytes = Vec::with_capacity(cpu_u16.len() * 2);
        for &v in &cpu_u16 {
            src_u16_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let src_buf = upload_storage_buffer(&rs.device, "test rgba16 src", &src_u16_bytes).unwrap();

        let mut enc = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &scratch.layer_scratch,
                &src_buf,
                &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_UNPACK_RGBA16, src_u32_offset: 0, _pad: 0 }],
            )
            .unwrap();
        pipes
            .encode_pack_layer_tiles(
                &rs.device,
                &mut enc,
                &scratch,
                &[GpuTilePackParams {
                    tile_slot: 0,
                    out_rgba8_slot: 0,
                    out_rgba16_slot: 0,
                    flags_lod_layer: pack_flags_lod_layer(true, 0, 0),
                    base_wx: [0; 4],
                    base_wy: [0; 4],
                    nonempty_flag_idx: 0,
                    _pad: [0; 3],
                }],
                true,
            )
            .unwrap();
        rs.queue.submit([enc.finish()]);

        let raw = readback_buffer_bytes(&rs.device, &rs.queue, &health, &scratch.packed_rgba16, u64::from(TILE_RGBA16_U32S) * 4);
        let gpu_u16: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(gpu_u16, cpu_u16, "Rgba16Unorm unpack->pack round-trip must have 0 diff");
    }

    #[test]
    fn all_33_brush_blend_modes_match_cpu_within_1_lsb_normal_and_preserve_alpha() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let assets = GpuBrushAssetPool::new(&rs.device, true);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 2, 1);

        // Pre-populate 16x16 backdrop grid in top-left 16x16 of tile: mix of transparent,
        // semi-transparent, pure black/white, primaries, greys, and near-edge values.
        let mut backdrop = vec![[0.0f32; 4]; TILE_PIXELS as usize];
        let cols: [[f32; 4]; 8] = [
            [0.0, 0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0, 1.0],
            [0.0, 0.0, 0.0, 1.0],
            [0.24, 0.25, 0.26, 1.0],
            [0.9, 0.2, 0.1, 1.0],
            [0.15, 0.75, 0.45, 0.75],
            [0.05, 0.15, 0.45, 0.5],
            [0.48, 0.48, 0.48, 0.5],
        ];
        for y in 0..8usize {
            for x in 0..8usize {
                let c = cols[(x + y) % cols.len()];
                backdrop[y * TILE_SIDE as usize + x] = c;
            }
        }
        let backdrop_u16 = pack_f32_to_rgba16(&backdrop);
        let mut backdrop_exact_f32 = vec![[0.0f32; 4]; TILE_PIXELS as usize];
        unpack_rgba16_to_f32(&backdrop_u16, &mut backdrop_exact_f32);
        let mut backdrop_bytes = Vec::with_capacity(backdrop_u16.len() * 2);
        for &v in &backdrop_u16 {
            backdrop_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let backdrop_buf = upload_storage_buffer(&rs.device, "blend backdrop", &backdrop_bytes).unwrap();

        let src_color = [0.78f32, 0.34, 0.62, 1.0];
        let stroke_opacity = 0.72f32;
        let all_modes: Vec<ColorBlendMode> = ColorBlendMode::layer_modes().collect();
        assert_eq!(all_modes.len(), 33);

        // Single uniform full-coverage aliased square dab covering 0..8 x 0..8.
        let (x0_x1, y0_y1) = GpuDab::pack_bounds(0, 8, 0, 8);
        let dab = GpuDab {
            x0_x1,
            y0_y1,
            flags: DAB_FLAG_ALIASED | DAB_FLAG_SQUARE,
            tip_meta_idx: GPU_NONE_INDEX,
            u0: -3.5,
            v0: -3.5,
            du_dx: 1.0,
            dv_dx: 0.0,
            du_dy: 0.0,
            dv_dy: 1.0,
            alpha: 1.0,
            opacity: 1.0,
            p0: 8.0,
            p1: 0.0,
            p2: 0.0,
            p3: 1.0,
            color: src_color,
            depth_param: 0.0,
            inv_rm: 0.125,
            aux0: 0.0,
            aux1: 0.0,
        };

        for &mode in &all_modes {
            if mode == ColorBlendMode::Dissolve {
                continue; // Dissolve tested separately with exact hash2 check below.
            }
            let mode_u32 = color_blend_mode_to_u32(mode);
            for preserve_alpha in [false, true] {
                let mut flags = STROKE_FLAG_ALIASED;
                if preserve_alpha {
                    flags |= STROKE_FLAG_PRESERVE_ALPHA;
                }
                let stroke = GpuStrokeParams {
                    tile_slot: 0,
                    dab_start: 0,
                    dab_count: 1,
                    flags,
                    blend_mode: mode_u32,
                    dual_mode: 0,
                    tex_mode: 0,
                    tex_meta_idx: GPU_NONE_INDEX,
                    color: src_color,
                    opacity: stroke_opacity,
                    tex_depth: 0.0,
                    dbx: 1.0,
                    dby: 1.0,
                    ..Default::default()
                };

                let mut enc = rs.device.create_command_encoder(&Default::default());
                pipes
                    .encode_clear_or_unpack_tiles(
                        &rs.device,
                        &mut enc,
                        &scratch.layer_scratch,
                        &backdrop_buf,
                        &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_UNPACK_RGBA16, src_u32_offset: 0, _pad: 0 }],
                    )
                    .unwrap();
                pipes.encode_raster_strokes(&rs.device, &mut enc, &assets, &scratch, &[stroke], &[dab]).unwrap();
                pipes
                    .encode_pack_layer_tiles(
                        &rs.device,
                        &mut enc,
                        &scratch,
                        &[GpuTilePackParams {
                            tile_slot: 0,
                            out_rgba8_slot: 0,
                            out_rgba16_slot: GPU_NONE_INDEX,
                            flags_lod_layer: pack_flags_lod_layer(true, 0, 0),
                            base_wx: [0; 4],
                            base_wy: [0; 4],
                            nonempty_flag_idx: 0,
                            _pad: [0; 3],
                        }],
                        true,
                    )
                    .unwrap();
                rs.queue.submit([enc.finish()]);
                let gpu_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 0);

                for y in 0..8usize {
                    for x in 0..8usize {
                        let idx = y * TILE_SIDE as usize + x;
                        let dst = backdrop_exact_f32[idx];
                        let cpu_f = if preserve_alpha {
                            if dst[3] <= 1e-6 {
                                dst
                            } else {
                                let inv_a = 1.0 / dst[3];
                                let ds = [(dst[0] * inv_a).clamp(0.0, 1.0), (dst[1] * inv_a).clamp(0.0, 1.0), (dst[2] * inv_a).clamp(0.0, 1.0), dst[3]];
                                let out = photocraft_color::blend::composite_atop(mode, ds, src_color, stroke_opacity);
                                [(out[0] * dst[3]).clamp(0.0, dst[3]), (out[1] * dst[3]).clamp(0.0, dst[3]), (out[2] * dst[3]).clamp(0.0, dst[3]), dst[3]]
                            }
                        } else {
                            let ds = if dst[3] > 1e-6 {
                                [(dst[0] / dst[3]).clamp(0.0, 1.0), (dst[1] / dst[3]).clamp(0.0, 1.0), (dst[2] / dst[3]).clamp(0.0, 1.0), dst[3]]
                            } else {
                                [0.0; 4]
                            };
                            let out = photocraft_color::blend::composite(mode, ds, src_color, stroke_opacity);
                            let a = out[3].clamp(0.0, 1.0);
                            [(out[0] * a).clamp(0.0, 1.0), (out[1] * a).clamp(0.0, 1.0), (out[2] * a).clamp(0.0, 1.0), a]
                        };
                        let a = (cpu_f[3].clamp(0.0, 1.0) * 255.0).round() as u8;
                        let cpu_u8 = if a == 0 {
                            [0; 4]
                        } else {
                            [
                                ((cpu_f[0].clamp(0.0, 1.0) * 255.0).round() as u8).min(a),
                                ((cpu_f[1].clamp(0.0, 1.0) * 255.0).round() as u8).min(a),
                                ((cpu_f[2].clamp(0.0, 1.0) * 255.0).round() as u8).min(a),
                                a,
                            ]
                        };
                        let g = gpu_px[idx];
                        for c in 0..4 {
                            let diff = g[c].abs_diff(cpu_u8[c]);
                            assert!(diff <= 1, "mode={mode:?} preserve_alpha={preserve_alpha} ({x},{y}) ch={c}: gpu={g:?} cpu={cpu_u8:?} (diff={diff})");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn round_sampled_wet_dual_texture_color_noise_dissolve_erase_behind_match_cpu() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let mut assets = GpuBrushAssetPool::new(&rs.device, false);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 1, 1);

        // Upload bristle tip, rake tip, and an 8x8 gradient pattern.
        let bristle = Mips::new(&bristle_tip(64, 41));
        let rake = Mips::new(&rake_tip(64, 3, 7));
        let pat = PatternImage { width: 8, height: 8, data: (0..64).map(|i| ((i * 19 + 7) % 64) as f32 / 63.0).collect() };
        assets.begin_batch();
        let bristle_meta = assets.ensure_tip_mips(&rs.device, &rs.queue, [1u8; 32], &bristle).unwrap();
        let rake_meta = assets.ensure_tip_mips(&rs.device, &rs.queue, [2u8; 32], &rake).unwrap();
        let pat_meta = assets.ensure_pattern(&rs.device, &rs.queue, [3u8; 32], &pat).unwrap();

        // 1. Test ALL 10 DualBrush mask_combine modes AND ALL 10 Texture texture_combine modes
        //    (both stroke-level and each_tip=true) against exact CPU mask_combine / texture_combine.
        let all_masks = [
            PaintMaskMode::Multiply,
            PaintMaskMode::Subtract,
            PaintMaskMode::Darken,
            PaintMaskMode::Overlay,
            PaintMaskMode::ColorDodge,
            PaintMaskMode::ColorBurn,
            PaintMaskMode::LinearBurn,
            PaintMaskMode::HardMix,
            PaintMaskMode::LinearHeight,
            PaintMaskMode::Height,
        ];
        let (x0_x1, y0_y1) = GpuDab::pack_bounds(4, 20, 4, 20);
        for &mm in &all_masks {
            let mm_u32 = paint_mask_mode_to_u32(mm);
            for each_tip in [false, true] {
                let d_main = GpuDab {
                    x0_x1,
                    y0_y1,
                    flags: DAB_FLAG_ALIASED | DAB_FLAG_SQUARE | if each_tip { DAB_FLAG_TEX_TIP } else { 0 },
                    tip_meta_idx: GPU_NONE_INDEX,
                    u0: -11.5,
                    v0: -11.5,
                    du_dx: 1.0,
                    dv_dx: 0.0,
                    du_dy: 0.0,
                    dv_dy: 1.0,
                    alpha: 0.65,
                    opacity: 1.0,
                    p0: 8.0,
                    p1: 0.0,
                    p2: 0.0,
                    p3: 1.0,
                    color: [0.8, 0.4, 0.2, 1.0],
                    depth_param: 0.6,
                    inv_rm: 0.125,
                    aux0: 0.0,
                    aux1: 0.0,
                };
                let d_dual = GpuDab { flags: DAB_FLAG_DUAL | DAB_FLAG_ALIASED | DAB_FLAG_SQUARE, alpha: 0.45, ..d_main };
                let stroke = GpuStrokeParams {
                    tile_slot: 0,
                    dab_start: 0,
                    dab_count: 2,
                    flags: STROKE_FLAG_HAS_DUAL | STROKE_FLAG_ALIASED | if !each_tip { STROKE_FLAG_HAS_STROKE_TEX } else { 0 },
                    blend_mode: 0,
                    dual_mode: mm_u32,
                    tex_mode: mm_u32,
                    tex_meta_idx: pat_meta,
                    color: [0.8, 0.4, 0.2, 1.0],
                    opacity: 0.9,
                    tex_depth: 0.6,
                    dbx: 1.0,
                    dby: 1.0,
                    tex_origin_x: 0.5,
                    tex_origin_y: 0.5,
                    tex_step_x: 1.0,
                    tex_step_y: 1.0,
                    ..Default::default()
                };

                let mut enc = rs.device.create_command_encoder(&Default::default());
                pipes
                    .encode_clear_or_unpack_tiles(
                        &rs.device,
                        &mut enc,
                        &scratch.layer_scratch,
                        &scratch.dummy_storage,
                        &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 }],
                    )
                    .unwrap();
                pipes.encode_raster_strokes(&rs.device, &mut enc, &assets, &scratch, &[stroke], &[d_main, d_dual]).unwrap();
                pipes
                    .encode_pack_layer_tiles(
                        &rs.device,
                        &mut enc,
                        &scratch,
                        &[GpuTilePackParams {
                            tile_slot: 0,
                            out_rgba8_slot: 0,
                            out_rgba16_slot: GPU_NONE_INDEX,
                            flags_lod_layer: pack_flags_lod_layer(true, 0, 0),
                            base_wx: [0; 4],
                            base_wy: [0; 4],
                            nonempty_flag_idx: 0,
                            _pad: [0; 3],
                        }],
                        true,
                    )
                    .unwrap();
                rs.queue.submit([enc.finish()]);
                let gpu_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 0);

                for ly in 4..20usize {
                    for lx in 4..20usize {
                        let t = pat.data[(ly % 8) * 8 + (lx % 8)];
                        let cov = if each_tip { texture_combine(mm, 1.0, t, 0.6) * 0.65 } else { 0.65 };
                        let mut m = mask_combine(mm, cov, 0.45, 1.0);
                        if !each_tip {
                            m = texture_combine(mm, m, t, 0.6);
                        }
                        let k = (m * 0.9).clamp(0.0, 1.0);
                        let a = (k * 255.0).round() as u8;
                        let expected = if a == 0 {
                            [0; 4]
                        } else {
                            [((0.8 * k * 255.0).round() as u8).min(a), ((0.4 * k * 255.0).round() as u8).min(a), ((0.2 * k * 255.0).round() as u8).min(a), a]
                        };
                        let g = gpu_px[ly * TILE_SIDE as usize + lx];
                        for c in 0..4 {
                            assert!(g[c].abs_diff(expected[c]) <= 1, "mask={mm:?} each_tip={each_tip} ({lx},{ly}) ch={c}: gpu={g:?} cpu={expected:?}");
                        }
                    }
                }
            }
        }

        // 2. Test sampled tips (bristle + rake), soft/hard/small-SSAA round, wet_edges,
        //    per_dab_color chronological ordering, Noise, Dissolve, Behind, and Erase!
        let d_bristle = make_sampled_dab(60.0, 60.0, 22.0, 64.0, 64.0, bristle_meta, 0.8, 1.0, [0.9, 0.2, 0.1, 1.0], DAB_FLAG_WET | DAB_FLAG_NOISE);
        let d_rake = make_sampled_dab(68.0, 62.0, 22.0, 64.0, 64.0, rake_meta, 0.7, 0.85, [0.1, 0.5, 0.9, 1.0], DAB_FLAG_WET | DAB_FLAG_NOISE);
        let d_small = make_round_dab(130.0, 130.0, 2.0, 0.4, 0.9, 1.0, [0.2, 0.9, 0.3, 1.0], 0);
        let d_soft = make_round_dab(140.0, 130.0, 18.0, 0.2, 0.6, 0.9, [0.8, 0.7, 0.1, 1.0], 0);

        let s_multi = GpuStrokeParams {
            tile_slot: 0,
            dab_start: 0,
            dab_count: 2,
            flags: STROKE_FLAG_WET_EDGES | STROKE_FLAG_PER_DAB_COLOR,
            blend_mode: 0,
            dual_mode: 0,
            tex_mode: 0,
            tex_meta_idx: GPU_NONE_INDEX,
            color: [1.0, 1.0, 1.0, 1.0],
            opacity: 0.95,
            tex_depth: 0.0,
            dbx: 1.0,
            dby: 1.0,
            hx0: 10,
            hy0: -5,
            fx0: 0.25,
            fy0: 0.75,
            ..Default::default()
        };
        let s_dissolve = GpuStrokeParams {
            tile_slot: 0,
            dab_start: 2,
            dab_count: 2,
            flags: STROKE_FLAG_DISSOLVE | STROKE_FLAG_BEHIND,
            blend_mode: 1,
            color: [0.3, 0.8, 0.4, 1.0],
            opacity: 0.75,
            dbx: 1.0,
            dby: 1.0,
            hx0: 10,
            hy0: -5,
            fx0: 0.25,
            fy0: 0.75,
            seed_lo: 0xCAFE_BABEu32,
            seed_hi: 0x1234_5678u32,
            ..Default::default()
        };
        let d_erase = make_round_dab(64.0, 61.0, 10.0, 1.0, 0.5, 1.0, [0.0; 4], 0);
        let s_erase = GpuStrokeParams {
            tile_slot: 0,
            dab_start: 4,
            dab_count: 1,
            flags: STROKE_FLAG_ERASE,
            blend_mode: 0,
            opacity: 1.0,
            dbx: 1.0,
            dby: 1.0,
            ..Default::default()
        };

        let mut enc = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &scratch.layer_scratch,
                &scratch.dummy_storage,
                &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 }],
            )
            .unwrap();
        pipes
            .encode_raster_strokes(&rs.device, &mut enc, &assets, &scratch, &[s_multi, s_dissolve, s_erase], &[d_bristle, d_rake, d_small, d_soft, d_erase])
            .unwrap();
        rs.queue.submit([enc.finish()]);
        let gpu_f32 = readback_f32_tile(&rs.device, &rs.queue, &health, &scratch, 0);

        // Compute exact CPU reference for the 3-stroke sequence.
        let mut cpu_layer = vec![[0.0f32; 4]; TILE_PIXELS as usize];
        // Stroke 1: bristle + rake with wet_edges, noise, per_dab_color.
        for ly in 30..95usize {
            for lx in 30..100usize {
                let mut cov = 0.0f32;
                let mut depth = 0.0f32;
                let mut col = [0.0f32; 4];
                for (mips_ref, d) in [(&bristle, &d_bristle), (&rake, &d_rake)] {
                    let txp = d.u0 + (lx as f32) * d.du_dx + (ly as f32) * d.du_dy;
                    let typ = d.v0 + (lx as f32) * d.dv_dx + (ly as f32) * d.dv_dy;
                    if txp < -1.0 || typ < -1.0 || txp > d.p0 + 1.0 || typ > d.p1 + 1.0 {
                        continue;
                    }
                    let s = mips_ref.sample_clamped(0, txp / d.p0, typ / d.p1);
                    if s <= 0.0 {
                        continue;
                    }
                    let mut val = s;
                    if val < 1.0 {
                        let hx = 10i32.wrapping_add((0.25f32 + lx as f32).floor() as i32);
                        let hy = (-5i32).wrapping_add((0.75f32 + ly as f32).floor() as i32);
                        let n = hash2(hx, hy, TEST_NOISE_SALT);
                        let hard = if n < val { 1.0 } else { 0.0 };
                        val += (hard - val) * 0.7;
                    }
                    let v = val * d.alpha;
                    if v <= 0.0 {
                        continue;
                    }
                    depth = depth.max((1.0f32 - (1.0f32 - s)).clamp(0.0, 1.0));
                    let nv = if d.opacity > cov { cov + v * (d.opacity - cov) } else { cov };
                    if nv > cov {
                        let k = if cov < 1.0 { (nv - cov) / (1.0 - cov) } else { 0.0 };
                        for c in 0..4 {
                            col[c] = d.color[c] * k + col[c] * (1.0 - k);
                        }
                        cov = nv;
                    }
                }
                if cov > 0.0 {
                    let rn = 1.0 - depth;
                    let t = ((rn - 0.5) / 0.5).clamp(0.0, 1.0);
                    let wet = 0.5 + 0.5 * t * t * (3.0 - 2.0 * t);
                    let k = (cov * wet * 0.95).clamp(0.0, 1.0);
                    if k > 0.0 {
                        let src =
                            [(col[0] / cov).clamp(0.0, 1.0), (col[1] / cov).clamp(0.0, 1.0), (col[2] / cov).clamp(0.0, 1.0), (col[3] / cov).clamp(0.0, 1.0)];
                        let sa = (src[3] * k).clamp(0.0, 1.0);
                        cpu_layer[ly * TILE_SIDE as usize + lx] = [src[0] * sa, src[1] * sa, src[2] * sa, sa];
                    }
                }
            }
        }
        // Stroke 2: small-SSAA + soft round with Dissolve + Behind.
        let seed = 0x1234_5678_CAFE_BABEu64;
        let sub = [-0.375f32, -0.125, 0.125, 0.375];
        for ly in 100..165usize {
            for lx in 115..175usize {
                let mut cov = 0.0f32;
                // d_small
                {
                    let u = d_small.u0 + lx as f32;
                    let v = d_small.v0 - ly as f32;
                    if u * u + v * v < d_small.p2 * d_small.p2 {
                        let mut sum = 0.0f32;
                        for sy in sub {
                            for sx in sub {
                                let dd = ((u + sx).powi(2) + (v - sy).powi(2)).sqrt();
                                sum += if dd <= d_small.p0 { 1.0 } else { soft_exp_cpu(((dd - d_small.p0) / d_small.p1).powi(2)) };
                            }
                        }
                        let vv = (sum / 16.0) * d_small.alpha;
                        if vv > 0.0 {
                            cov += vv * (d_small.opacity - cov);
                        }
                    }
                }
                // d_soft
                {
                    let u = d_soft.u0 + lx as f32;
                    let v = d_soft.v0 - ly as f32;
                    let d2 = u * u + v * v;
                    if d2 < d_soft.p2 * d_soft.p2 && cov < d_soft.opacity {
                        let dd = d2.sqrt();
                        let val = if dd <= d_soft.p0 { 1.0 } else { soft_exp_cpu(((dd - d_soft.p0) / d_soft.p1).powi(2)) };
                        let vv = val * d_soft.alpha;
                        if vv > 0.0 {
                            cov += vv * (d_soft.opacity - cov);
                        }
                    }
                }
                let mut k = (cov * 0.75).clamp(0.0, 1.0);
                if k > 0.0 {
                    let hx = 10i32.wrapping_add((0.25f32 + lx as f32).floor() as i32);
                    let hy = (-5i32).wrapping_add((0.75f32 + ly as f32).floor() as i32);
                    k = if hash2(hx, hy, seed) < k { 1.0 } else { 0.0 };
                    if k > 0.0 {
                        let idx = ly * TILE_SIDE as usize + lx;
                        let dst = cpu_layer[idx];
                        let keep = (1.0 - dst[3]).clamp(0.0, 1.0);
                        cpu_layer[idx] = [
                            (dst[0] + 0.3 * k * keep).clamp(0.0, 1.0),
                            (dst[1] + 0.8 * k * keep).clamp(0.0, 1.0),
                            (dst[2] + 0.4 * k * keep).clamp(0.0, 1.0),
                            (dst[3] + k * keep).clamp(0.0, 1.0),
                        ];
                    }
                }
            }
        }
        // Stroke 3: Erase round over bristle/rake overlap.
        for ly in 45..80usize {
            for lx in 45..80usize {
                let u = d_erase.u0 + lx as f32;
                let v = d_erase.v0 - ly as f32;
                let d2 = u * u + v * v;
                if d2 < d_erase.p2 * d_erase.p2 {
                    let dd = d2.sqrt();
                    let val = if dd <= d_erase.p0 { 1.0 } else { soft_exp_cpu(((dd - d_erase.p0) / d_erase.p1).powi(2)) };
                    let k = (val * d_erase.alpha).clamp(0.0, 1.0);
                    if k > 0.0 {
                        let keep = 1.0 - k;
                        for ch in &mut cpu_layer[ly * TILE_SIDE as usize + lx] {
                            *ch *= keep;
                        }
                    }
                }
            }
        }

        let mut max_f_diff = 0.0f32;
        for (i, (g, c)) in gpu_f32.iter().zip(&cpu_layer).enumerate() {
            for ch in 0..4 {
                let d = (g[ch] - c[ch]).abs();
                if d > max_f_diff {
                    max_f_diff = d;
                }
                assert!(d <= 1e-3, "px {i} ch {ch}: gpu={g:?} cpu={c:?} diff={d}");
            }
        }
        assert!(max_f_diff <= 1e-3, "max float diff {max_f_diff} exceeded 1e-3");
    }

    #[test]
    fn legacy_capsule_and_rect_items_fill_blend_media_summary_match_cpu() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 1, 1);

        // 1. Legacy capsule (multi-segment) + 2. Fill patch + 3. Blend patch + 4. MediaNearest + 5. SummaryBox.
        let pts = vec![[20.0f32, 20.0], [60.0, 35.0], [40.0, 70.0]];
        let cap =
            GpuCapsuleParams { tile_slot: 0, pt_start: 0, pt_count: 3, flags: 0, outer: 6.5, sub_scale: 1.0, _pad0: 0, _pad1: 0, color: [0.2, 0.4, 0.9, 0.85] };

        let mut payload = Vec::<u8>::new();
        // Fill mask 4x4 Gray8 at offset 0.
        let fill_mask_off = 0u32;
        let fill_mask: Vec<u8> = (0..16).map(|i| ((i * 17) as u8).max(32)).collect();
        payload.extend_from_slice(&fill_mask);

        // Blend patch 4x4 premul RGBA8 + Gray8 mask.
        let blend_rgba_off = payload.len() as u32;
        let blend_rgba: Vec<u8> = (0..16).flat_map(|i| [200u8, (i * 12) as u8, 50, 220]).collect();
        payload.extend_from_slice(&blend_rgba);
        let blend_mask_off = payload.len() as u32;
        let blend_mask: Vec<u8> = (0..16).map(|i| if i % 3 == 0 { 0 } else { 180 }).collect();
        payload.extend_from_slice(&blend_mask);

        // Media 2x2 straight RGBA8.
        let media_off = payload.len() as u32;
        let media_rgba: Vec<u8> = vec![255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 0, 192];
        payload.extend_from_slice(&media_rgba);

        // Premultiplied RGBA8 summary rect (`RECT_KIND_RGBA_OVER | RECT_FLAG_PREMUL_SRC`).
        let premul_rect_off = payload.len() as u32;
        let premul_rgba: Vec<u8> = vec![100, 50, 25, 200, 40, 120, 80, 160, 0, 0, 0, 0, 150, 150, 150, 200];
        payload.extend_from_slice(&premul_rgba);

        // SummaryBox 1 subcell (8 f32 = 32 B) aligned to 4 bytes.
        while !payload.len().is_multiple_of(4) {
            payload.push(0);
        }
        let summary_off = payload.len() as u32;
        for f in [180.25f32, 180.5, 184.75, 183.25, 0.6, 0.2, 0.1, 0.8] {
            payload.extend_from_slice(&f.to_le_bytes());
        }

        let rect_items = vec![
            GpuRectItemParams {
                tile_slot: 0,
                kind: RECT_KIND_FILL,
                flags: 0,
                src_w: 4,
                src_h: 4,
                rgba_byte_offset: 0,
                mask_byte_offset: fill_mask_off,
                _pad: 0,
                start_x: 80.0,
                start_y: 80.0,
                size_x: 16.0,
                size_y: 16.0,
                bounds: [80, 80, 96, 96],
                color: [0.9, 0.3, 0.1, 0.8],
            },
            GpuRectItemParams {
                tile_slot: 0,
                kind: RECT_KIND_BLEND,
                flags: RECT_FLAG_PRESERVE_ALPHA,
                src_w: 4,
                src_h: 4,
                rgba_byte_offset: blend_rgba_off,
                mask_byte_offset: blend_mask_off,
                _pad: 0,
                start_x: 84.0,
                start_y: 84.0,
                size_x: 12.0,
                size_y: 12.0,
                bounds: [84, 84, 96, 96],
                color: [0.0; 4],
            },
            GpuRectItemParams {
                tile_slot: 0,
                kind: RECT_KIND_RGBA_OVER,
                flags: 0,
                src_w: 2,
                src_h: 2,
                rgba_byte_offset: media_off,
                mask_byte_offset: 0,
                _pad: 0,
                start_x: 120.0,
                start_y: 120.0,
                size_x: 8.0,
                size_y: 8.0,
                bounds: [120, 120, 128, 128],
                color: [0.0; 4],
            },
            GpuRectItemParams {
                tile_slot: 0,
                kind: RECT_KIND_RGBA_OVER,
                flags: RECT_FLAG_PREMUL_SRC,
                src_w: 2,
                src_h: 2,
                rgba_byte_offset: premul_rect_off,
                mask_byte_offset: 0,
                _pad: 0,
                start_x: 150.0,
                start_y: 150.0,
                size_x: 4.0,
                size_y: 4.0,
                bounds: [150, 150, 154, 154],
                color: [0.0; 4],
            },
            GpuRectItemParams {
                tile_slot: 0,
                kind: RECT_KIND_SUMMARY_BOX,
                flags: 0,
                src_w: 1,
                src_h: 0,
                rgba_byte_offset: summary_off,
                mask_byte_offset: 0,
                _pad: 0,
                start_x: 0.0,
                start_y: 0.0,
                size_x: 0.0,
                size_y: 0.0,
                bounds: [0; 4],
                color: [0.0; 4],
            },
        ];

        let mut enc = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &scratch.layer_scratch,
                &scratch.dummy_storage,
                &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 }],
            )
            .unwrap();
        pipes.encode_raster_legacy_capsules(&rs.device, &mut enc, &scratch, &[cap], &pts).unwrap();
        pipes.encode_composite_rect_items(&rs.device, &mut enc, &scratch, &rect_items, &payload).unwrap();
        rs.queue.submit([enc.finish()]);

        let gpu_f32 = readback_f32_tile(&rs.device, &rs.queue, &health, &scratch, 0);
        // Compute exact CPU oracle across the full 260x260 tile for all 5 composited items:
        let mut cpu_layer = vec![[0.0f32; 4]; TILE_PIXELS as usize];
        // 1. Legacy capsule (`raster_capsule_f64` + `rasterize_legacy_stroke_in_tile`)
        for ly in 0..TILE_SIDE as usize {
            let y = ly as f32 + 0.5;
            for lx in 0..TILE_SIDE as usize {
                let x = lx as f32 + 0.5;
                let mut cov = 0.0f32;
                for seg in pts.windows(2) {
                    let (a, b) = (seg[0], seg[1]);
                    let dx = b[0] - a[0];
                    let dy = b[1] - a[1];
                    let len2 = dx * dx + dy * dy;
                    let t = (((x - a[0]) * dx + (y - a[1]) * dy) / len2).clamp(0.0, 1.0);
                    let rx = x - (a[0] + dx * t);
                    let ry = y - (a[1] + dy * t);
                    let d2 = rx * rx + ry * ry;
                    if d2 < cap.outer * cap.outer {
                        cov = cov.max((cap.outer - d2.sqrt()).clamp(0.0, 1.0) * cap.sub_scale);
                    }
                }
                if cov > 0.0 {
                    let a = (cov * cap.color[3]).clamp(0.0, 1.0);
                    let inv = 1.0 - a;
                    let dst = &mut cpu_layer[ly * TILE_SIDE as usize + lx];
                    dst[0] = cap.color[0] * a + dst[0] * inv;
                    dst[1] = cap.color[1] * a + dst[1] * inv;
                    dst[2] = cap.color[2] * a + dst[2] * inv;
                    dst[3] = a + dst[3] * inv;
                }
            }
        }
        // 2. Fill patch (`sample_gray8_bilinear` + `fill_src_over`)
        let sample_gray = |buf: &[u8], w: usize, h: usize, fx: f32, fy: f32| -> f32 {
            let cx = fx.clamp(0.0, (w - 1) as f32);
            let cy = fy.clamp(0.0, (h - 1) as f32);
            let x0 = cx.floor() as usize;
            let y0 = cy.floor() as usize;
            let x1 = (x0 + 1).min(w - 1);
            let y1 = (y0 + 1).min(h - 1);
            let tx = cx - x0 as f32;
            let ty = cy - y0 as f32;
            let g = |x: usize, y: usize| f32::from(buf[y * w + x]) / 255.0;
            let top = g(x0, y0) + (g(x1, y0) - g(x0, y0)) * tx;
            let bot = g(x0, y1) + (g(x1, y1) - g(x0, y1)) * tx;
            (top + (bot - top) * ty).clamp(0.0, 1.0)
        };
        for ly in 80..96usize {
            let v = (ly as f32 + 0.5 - 80.0) / 16.0;
            let fy = v * 4.0 - 0.5;
            for lx in 80..96usize {
                let u = (lx as f32 + 0.5 - 80.0) / 16.0;
                let fx = u * 4.0 - 0.5;
                let m = sample_gray(&fill_mask, 4, 4, fx, fy);
                let src_a = (0.8 * m).clamp(0.0, 1.0);
                let inv = 1.0 - src_a;
                let dst = &mut cpu_layer[ly * TILE_SIDE as usize + lx];
                let a = (src_a + dst[3] * inv).clamp(0.0, 1.0);
                dst[0] = (0.9 * src_a + dst[0] * inv).clamp(0.0, a);
                dst[1] = (0.3 * src_a + dst[1] * inv).clamp(0.0, a);
                dst[2] = (0.1 * src_a + dst[2] * inv).clamp(0.0, a);
                dst[3] = a;
            }
        }
        // 3. Blend patch (`sample_blend_rgba8_bilinear` + `blend_replace_lerp` with preserve_alpha=true)
        for ly in 84..96usize {
            let v = (ly as f32 + 0.5 - 84.0) / 12.0;
            let cy = (v * 4.0 - 0.5).clamp(0.0, 3.0);
            let y0 = cy.floor() as usize;
            let y1 = (y0 + 1).min(3);
            let ty = cy - y0 as f32;
            for lx in 84..96usize {
                let u = (lx as f32 + 0.5 - 84.0) / 12.0;
                let cx = (u * 4.0 - 0.5).clamp(0.0, 3.0);
                let x0 = cx.floor() as usize;
                let x1 = (x0 + 1).min(3);
                let tx = cx - x0 as f32;
                let taps = [(x0, y0, (1.0 - tx) * (1.0 - ty)), (x1, y0, tx * (1.0 - ty)), (x0, y1, (1.0 - tx) * ty), (x1, y1, tx * ty)];
                let mut sum_wm = 0.0f32;
                let mut acc = [0.0f32; 4];
                for (x, y, wt) in taps {
                    let idx = y * 4 + x;
                    let m = f32::from(blend_mask[idx]) / 255.0;
                    let wm = wt * m;
                    if wm <= 0.0 {
                        continue;
                    }
                    let off = idx * 4;
                    let pa = f32::from(blend_rgba[off + 3]) / 255.0;
                    let p = [
                        (f32::from(blend_rgba[off]) / 255.0).min(pa),
                        (f32::from(blend_rgba[off + 1]) / 255.0).min(pa),
                        (f32::from(blend_rgba[off + 2]) / 255.0).min(pa),
                        pa,
                    ];
                    sum_wm += wm;
                    for c in 0..4 {
                        acc[c] += wm * p[c];
                    }
                }
                if sum_wm <= 1e-6 {
                    continue;
                }
                let m = sum_wm.clamp(0.0, 1.0);
                let inv_s = 1.0 / sum_wm;
                let pa = (acc[3] * inv_s).clamp(0.0, 1.0);
                let pr = (acc[0] * inv_s).clamp(0.0, pa);
                let pg = (acc[1] * inv_s).clamp(0.0, pa);
                let pb = (acc[2] * inv_s).clamp(0.0, pa);
                let dst = &mut cpu_layer[ly * TILE_SIDE as usize + lx];
                let dst_a = dst[3].clamp(0.0, 1.0);
                if dst_a > 1e-6 && pa > 1e-6 {
                    let inv_m = 1.0 - m;
                    dst[0] = (dst[0] * inv_m + ((pr / pa).clamp(0.0, 1.0) * dst_a) * m).clamp(0.0, dst_a);
                    dst[1] = (dst[1] * inv_m + ((pg / pa).clamp(0.0, 1.0) * dst_a) * m).clamp(0.0, dst_a);
                    dst[2] = (dst[2] * inv_m + ((pb / pa).clamp(0.0, 1.0) * dst_a) * m).clamp(0.0, dst_a);
                }
            }
        }
        // 4. MediaNearest (straight) + 4b. Premul RectRgbaOver
        for ly in 120..128usize {
            let sy = ((((ly as f32 + 0.5 - 120.0) / 8.0) * 2.0).floor() as usize).min(1);
            for lx in 120..128usize {
                let sx = ((((lx as f32 + 0.5 - 120.0) / 8.0) * 2.0).floor() as usize).min(1);
                let off = (sy * 2 + sx) * 4;
                let a = f32::from(media_rgba[off + 3]) / 255.0;
                let inv = 1.0 - a;
                let dst = &mut cpu_layer[ly * TILE_SIDE as usize + lx];
                dst[0] = f32::from(media_rgba[off]) / 255.0 * a + dst[0] * inv;
                dst[1] = f32::from(media_rgba[off + 1]) / 255.0 * a + dst[1] * inv;
                dst[2] = f32::from(media_rgba[off + 2]) / 255.0 * a + dst[2] * inv;
                dst[3] = a + dst[3] * inv;
            }
        }
        for ly in 150..154usize {
            let sy = ((((ly as f32 + 0.5 - 150.0) / 4.0) * 2.0).floor() as usize).min(1);
            for lx in 150..154usize {
                let sx = ((((lx as f32 + 0.5 - 150.0) / 4.0) * 2.0).floor() as usize).min(1);
                let off = (sy * 2 + sx) * 4;
                let a = f32::from(premul_rgba[off + 3]) / 255.0;
                if a <= 0.0 {
                    continue;
                }
                let inv = 1.0 - a;
                let dst = &mut cpu_layer[ly * TILE_SIDE as usize + lx];
                let out_a = (a + dst[3] * inv).clamp(0.0, 1.0);
                dst[0] = ((f32::from(premul_rgba[off]) / 255.0).min(a) + dst[0] * inv).clamp(0.0, out_a);
                dst[1] = ((f32::from(premul_rgba[off + 1]) / 255.0).min(a) + dst[1] * inv).clamp(0.0, out_a);
                dst[2] = ((f32::from(premul_rgba[off + 2]) / 255.0).min(a) + dst[2] * inv).clamp(0.0, out_a);
                dst[3] = out_a;
            }
        }
        // 5. SummaryBox
        for ly in 180..185usize {
            let oy = (183.25f32.min((ly + 1) as f32) - 180.5f32.max(ly as f32)).clamp(0.0, 1.0);
            for lx in 180..186usize {
                let ox = (184.75f32.min((lx + 1) as f32) - 180.25f32.max(lx as f32)).clamp(0.0, 1.0);
                let w = ox * oy;
                if w > 0.0 {
                    let sa = (0.8 * w).clamp(0.0, 1.0);
                    let inv = 1.0 - sa;
                    let dst = &mut cpu_layer[ly * TILE_SIDE as usize + lx];
                    dst[0] = (0.6 * w + dst[0] * inv).clamp(0.0, 1.0);
                    dst[1] = (0.2 * w + dst[1] * inv).clamp(0.0, 1.0);
                    dst[2] = (0.1 * w + dst[2] * inv).clamp(0.0, 1.0);
                    dst[3] = (sa + dst[3] * inv).clamp(0.0, 1.0);
                }
            }
        }

        for (i, (g, c)) in gpu_f32.iter().zip(&cpu_layer).enumerate() {
            for ch in 0..4 {
                let d = (g[ch] - c[ch]).abs();
                assert!(d <= 1e-4, "rect/capsule px {i} ch {ch}: gpu={g:?} cpu={c:?} diff={d}");
            }
        }
    }

    #[test]
    fn live_incremental_stamp_and_finalize_is_bit_exact_with_single_shot() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let mut assets = GpuBrushAssetPool::new(&rs.device, false);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 2, 1);

        let bristle = Mips::new(&bristle_tip(64, 41));
        assets.begin_batch();
        let bristle_meta = assets.ensure_tip_mips(&rs.device, &rs.queue, [9u8; 32], &bristle).unwrap();

        // Create a 1-slice 260x260 Texture2DArray acting as PerLayerTileAtlas with a non-empty base tile.
        let atlas_tex = rs.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("live test atlas"),
            size: wgpu::Extent3d { width: TILE_SIDE, height: TILE_SIDE, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let mut base_bytes = vec![0u8; (TILE_PIXELS as usize) * 4];
        for ly in 0..TILE_SIDE as usize {
            for lx in 0..TILE_SIDE as usize {
                let off = (ly * TILE_SIDE as usize + lx) * 4;
                if lx >= 40 && lx < 160 && ly >= 40 && ly < 160 {
                    base_bytes[off] = 40;
                    base_bytes[off + 1] = 100;
                    base_bytes[off + 2] = 160;
                    base_bytes[off + 3] = 200;
                }
            }
        }
        rs.queue.write_texture(
            wgpu::TexelCopyTextureInfo { texture: &atlas_tex, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            &base_bytes,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(TILE_SIDE * 4), rows_per_image: Some(TILE_SIDE) },
            wgpu::Extent3d { width: TILE_SIDE, height: TILE_SIDE, depth_or_array_layers: 1 },
        );
        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor { dimension: Some(wgpu::TextureViewDimension::D2Array), ..Default::default() });

        let live_accum = rs.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live test accum"),
            size: u64::from(TILE_PIXELS) * 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let live_col = rs.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("live test col"),
            size: u64::from(TILE_PIXELS) * 16,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let d0 = make_sampled_dab(70.0, 75.0, 26.0, 64.0, 64.0, bristle_meta, 0.55, 0.9, [0.95, 0.25, 0.1, 1.0], DAB_FLAG_WET);
        let d1 = make_sampled_dab(84.0, 82.0, 26.0, 64.0, 64.0, bristle_meta, 0.65, 0.95, [0.2, 0.85, 0.3, 1.0], DAB_FLAG_WET);
        let d2 = make_sampled_dab(98.0, 88.0, 26.0, 64.0, 64.0, bristle_meta, 0.70, 1.0, [0.15, 0.35, 0.95, 1.0], DAB_FLAG_WET);

        let tile = TileKey { lod: 2, tx: -3, ty: 5 };
        let base_wx = i128_to_u32x4(tile.tx * 256 - 2);
        let base_wy = i128_to_u32x4(tile.ty * 256 - 2);
        let stroke_base = GpuStrokeParams {
            tile_slot: 0,
            dab_start: 0,
            dab_count: 1,
            flags: STROKE_FLAG_WET_EDGES | STROKE_FLAG_PER_DAB_COLOR,
            blend_mode: color_blend_mode_to_u32(ColorBlendMode::Multiply),
            dual_mode: 0,
            tex_mode: 0,
            tex_meta_idx: GPU_NONE_INDEX,
            color: [1.0; 4],
            opacity: 0.85,
            tex_depth: 0.0,
            dbx: 1.0,
            dby: 1.0,
            ..Default::default()
        };

        // Path A (Incremental): clear live_accum & live_col -> stamp d0 -> stamp d1 -> finalize with tail d2 into slot 0.
        let mut enc = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &live_accum,
                &scratch.dummy_storage,
                &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 }],
            )
            .unwrap();
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &live_col,
                &scratch.dummy_storage,
                &[GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 }],
            )
            .unwrap();
        pipes.encode_live_stamp_committed(&rs.device, &mut enc, &assets, &scratch, &live_accum, Some(&live_col), &[stroke_base], &[d0]).unwrap();
        pipes.encode_live_stamp_committed(&rs.device, &mut enc, &assets, &scratch, &live_accum, Some(&live_col), &[stroke_base], &[d1]).unwrap();
        let comp_a = GpuLiveCompositeParams {
            base_mode: LIVE_BASE_EXACT_SLOT,
            base_slice: 0,
            base_origin_x: 0,
            base_origin_y: 0,
            base_sub_px: [0.0, 0.0, TILE_SIDE as f32, TILE_SIDE as f32],
            live_accum_slot: 0,
            out_rgba8_slot: 0,
            flags_lod_layer: pack_flags_lod_layer(false, tile.lod, 1),
            _pad: 0,
            base_wx,
            base_wy,
        };
        pipes
            .encode_live_finalize_and_composite(
                &rs.device,
                &mut enc,
                &assets,
                &scratch,
                &live_accum,
                Some(&live_col),
                &atlas_view,
                &scratch.packed_rgba8,
                &[(stroke_base, comp_a)],
                &[d2],
            )
            .unwrap();
        rs.queue.submit([enc.finish()]);
        let inc_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 0);

        // Path B (Single-shot): live_accum_slot = GPU_NONE_INDEX, all 3 dabs [d0, d1, d2] in tail_dabs -> slot 1.
        let stroke_all = GpuStrokeParams { dab_count: 3, ..stroke_base };
        let comp_b = GpuLiveCompositeParams { live_accum_slot: GPU_NONE_INDEX, out_rgba8_slot: 1, ..comp_a };
        let mut enc2 = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_live_finalize_and_composite(
                &rs.device,
                &mut enc2,
                &assets,
                &scratch,
                &live_accum,
                Some(&live_col),
                &atlas_view,
                &scratch.packed_rgba8,
                &[(stroke_all, comp_b)],
                &[d0, d1, d2],
            )
            .unwrap();
        rs.queue.submit([enc2.finish()]);
        let oneshot_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 1);

        assert_eq!(max_rgba8_diff(&inc_px, &oneshot_px), 0, "Incremental live stamp + tail must be 0-LSB identical to single-shot");
        // Untouched base pixel (45, 45) must remain exact [40, 100, 160, 200] (no double-dither).
        assert_eq!(inc_px[45 * TILE_SIDE as usize + 45], [40, 100, 160, 200]);

        // Also exercise LIVE_BASE_EMPTY, LIVE_BASE_COARSE_BILINEAR, and LIVE_BASE_COARSE_NEAREST cleanly.
        let comp_empty = GpuLiveCompositeParams { base_mode: LIVE_BASE_EMPTY, live_accum_slot: GPU_NONE_INDEX, out_rgba8_slot: 0, ..comp_a };
        let comp_coarse_bi = GpuLiveCompositeParams {
            base_mode: LIVE_BASE_COARSE_BILINEAR,
            base_sub_px: [40.0, 40.0, 160.0, 160.0],
            live_accum_slot: GPU_NONE_INDEX,
            out_rgba8_slot: 1,
            ..comp_a
        };
        let mut enc3 = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_live_finalize_and_composite(
                &rs.device,
                &mut enc3,
                &assets,
                &scratch,
                &live_accum,
                Some(&live_col),
                &atlas_view,
                &scratch.packed_rgba8,
                &[(GpuStrokeParams { dab_count: 0, ..stroke_base }, comp_empty), (GpuStrokeParams { dab_count: 0, ..stroke_base }, comp_coarse_bi)],
                &[],
            )
            .unwrap();
        rs.queue.submit([enc3.finish()]);
        let empty_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 0);
        let coarse_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 1);
        assert_eq!(empty_px[0], [0, 0, 0, 0]);
        assert_eq!(coarse_px[130 * TILE_SIDE as usize + 130], [40, 100, 160, 200]);

        let comp_coarse_nn = GpuLiveCompositeParams {
            base_mode: LIVE_BASE_COARSE_NEAREST,
            base_sub_px: [40.0, 40.0, 160.0, 160.0],
            live_accum_slot: GPU_NONE_INDEX,
            out_rgba8_slot: 0,
            ..comp_a
        };
        let mut enc4 = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_live_finalize_and_composite(
                &rs.device,
                &mut enc4,
                &assets,
                &scratch,
                &live_accum,
                Some(&live_col),
                &atlas_view,
                &scratch.packed_rgba8,
                &[(GpuStrokeParams { dab_count: 0, ..stroke_base }, comp_coarse_nn)],
                &[],
            )
            .unwrap();
        rs.queue.submit([enc4.finish()]);
        let coarse_nn_px = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 0);
        assert_eq!(coarse_nn_px[130 * TILE_SIDE as usize + 130], [40, 100, 160, 200]);
    }

    #[test]
    fn aliased_round_square_sampled_ssaa_and_capsule_erase_preserve_alpha_and_nonempty_flags() {
        let _lock = photocraft_testkit::gpu_lock();
        let rs = egui_kittest::wgpu::create_render_state(crate::gpu_canvas::wgpu_setup(), Default::default());
        let health = photocraft_gpu::DeviceHealth::watch(&rs.device);

        let pipes = GpuBrushPipelines::new(&rs.device);
        let mut assets = GpuBrushAssetPool::new(&rs.device, true);
        assert!(assets.vram_bytes() > 0);
        let scratch = GpuTileScratchPool::new_with_slots(&rs.device, 2, 1);

        let bristle = Mips::new(&bristle_tip(32, 11));
        assets.begin_batch();
        let bristle_meta = assets.ensure_tip_mips(&rs.device, &rs.queue, [7u8; 32], &bristle).unwrap();

        // 1. Aliased round, aliased round 4x4 SSAA, aliased square 4x4 SSAA, and aliased sampled tip
        //    matching run3-engine #26 layout verbatim!
        let (x0_x1, y0_y1) = GpuDab::pack_bounds(0, 80, 0, 80);
        let d_aliased_round = GpuDab {
            x0_x1,
            y0_y1,
            flags: DAB_FLAG_ALIASED,
            tip_meta_idx: GPU_NONE_INDEX,
            u0: 0.5 - 20.5,
            v0: 0.5 - 20.5,
            du_dx: 1.0,
            du_dy: 0.0,
            dv_dx: 0.0,
            dv_dy: -1.0,
            alpha: 1.0,
            opacity: 1.0,
            p0: 5.0,
            p1: 0.5,
            p2: 0.5,
            p3: 6.5,
            color: [1.0; 4],
            depth_param: 0.0,
            inv_rm: 0.2,
            aux0: 0.0,
            aux1: 0.0,
        };
        let d_aliased_round_ssaa = GpuDab { flags: DAB_FLAG_ALIASED | DAB_FLAG_ALIASED_SSAA, u0: 0.5 - 40.5, ..d_aliased_round };
        let d_aliased_sq_ssaa =
            GpuDab { flags: DAB_FLAG_ALIASED | DAB_FLAG_SQUARE | DAB_FLAG_ALIASED_SSAA, u0: 0.5 - 60.5, v0: 0.5 - 20.5, p0: 4.0, ..d_aliased_round };
        let d_aliased_sampled = GpuDab {
            x0_x1,
            y0_y1,
            flags: DAB_FLAG_ALIASED | DAB_FLAG_SAMPLED,
            tip_meta_idx: bristle_meta,
            u0: 0.5 - 30.5,
            v0: 0.5 - 55.5,
            du_dx: 1.0,
            du_dy: 0.0,
            dv_dx: 0.0,
            dv_dy: 1.0,
            alpha: 1.0,
            opacity: 1.0,
            p0: 32.0,
            p1: 32.0,
            p2: 0.5,
            p3: 0.5,
            color: [1.0; 4],
            depth_param: 0.0,
            inv_rm: 1.0 / 16.0,
            aux0: 0.0,
            aux1: 0.0,
        };

        let s_aliased = GpuStrokeParams {
            tile_slot: 0,
            dab_start: 0,
            dab_count: 4,
            flags: STROKE_FLAG_ALIASED,
            blend_mode: 0,
            color: [0.8, 0.2, 0.5, 1.0],
            opacity: 1.0,
            dbx: 1.0,
            dby: 1.0,
            ..Default::default()
        };

        // 2. Single-point capsule + preserve_alpha recolor + erase capsule.
        let pts = vec![[20.5f32, 20.5]];
        let cap_recolor = GpuCapsuleParams {
            tile_slot: 0,
            pt_start: 0,
            pt_count: 1,
            flags: CAPSULE_FLAG_PRESERVE_ALPHA,
            outer: 4.0,
            sub_scale: 1.0,
            _pad0: 0,
            _pad1: 0,
            color: [0.1, 0.9, 0.2, 1.0],
        };
        let cap_erase = GpuCapsuleParams { flags: CAPSULE_FLAG_ERASE, outer: 2.0, ..cap_recolor };

        let mut enc = rs.device.create_command_encoder(&Default::default());
        pipes
            .encode_clear_or_unpack_tiles(
                &rs.device,
                &mut enc,
                &scratch.layer_scratch,
                &scratch.dummy_storage,
                &[
                    GpuClearUnpackParams { tile_slot: 0, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 },
                    GpuClearUnpackParams { tile_slot: 1, mode: CLEAR_MODE_ZERO, src_u32_offset: 0, _pad: 0 },
                ],
            )
            .unwrap();
        pipes
            .encode_raster_strokes(
                &rs.device,
                &mut enc,
                &assets,
                &scratch,
                &[s_aliased],
                &[d_aliased_round, d_aliased_round_ssaa, d_aliased_sq_ssaa, d_aliased_sampled],
            )
            .unwrap();
        pipes.encode_raster_legacy_capsules(&rs.device, &mut enc, &scratch, &[cap_recolor, cap_erase], &pts).unwrap();
        pipes
            .encode_pack_layer_tiles(
                &rs.device,
                &mut enc,
                &scratch,
                &[
                    GpuTilePackParams {
                        tile_slot: 0,
                        out_rgba8_slot: 0,
                        out_rgba16_slot: GPU_NONE_INDEX,
                        flags_lod_layer: pack_flags_lod_layer(true, 0, 0),
                        base_wx: [0; 4],
                        base_wy: [0; 4],
                        nonempty_flag_idx: 0,
                        _pad: [0; 3],
                    },
                    GpuTilePackParams {
                        tile_slot: 1,
                        out_rgba8_slot: 1,
                        out_rgba16_slot: GPU_NONE_INDEX,
                        flags_lod_layer: pack_flags_lod_layer(true, 0, 0),
                        base_wx: [0; 4],
                        base_wy: [0; 4],
                        nonempty_flag_idx: 1,
                        _pad: [0; 3],
                    },
                ],
                true,
            )
            .unwrap();
        rs.queue.submit([enc.finish()]);

        let px0 = readback_rgba8_tile(&rs.device, &rs.queue, &health, &scratch, 0);
        // Center (20, 20) was erased by cap_erase -> transparent.
        assert_eq!(px0[20 * TILE_SIDE as usize + 20], [0, 0, 0, 0]);
        // Ring (23, 20) was recolored green via preserve_alpha -> green dominant, full alpha.
        let p_ring = px0[20 * TILE_SIDE as usize + 23];
        assert!(p_ring[1] > 200 && p_ring[3] == 255, "recolor ring={p_ring:?}");
        // Aliased square center (60, 20) painted magenta.
        let p_sq = px0[20 * TILE_SIDE as usize + 60];
        assert_eq!(p_sq[3], 255);
        // Aliased sampled tip around (30, 55) painted non-zero binary alpha.
        assert!((40..70).any(|y| (15..45).any(|x| px0[y * TILE_SIDE as usize + x][3] == 255)));

        let flags_bytes = readback_buffer_bytes(&rs.device, &rs.queue, &health, &scratch.nonempty_flags, 16);
        let flag0 = u32::from_le_bytes([flags_bytes[0], flags_bytes[1], flags_bytes[2], flags_bytes[3]]);
        let flag1 = u32::from_le_bytes([flags_bytes[4], flags_bytes[5], flags_bytes[6], flags_bytes[7]]);
        assert_eq!(flag0, 1, "non-empty tile 0 must set nonempty_flags[0] = 1");
        assert_eq!(flag1, 0, "empty tile 1 must leave nonempty_flags[1] = 0");
    }
}
