use super::err;
use crate::Result;
use photocraft_codecs::{ChannelLayout, DecodeOptions, Format, Limits as CodecLimits, SampleType};
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::{MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, PatchAssetRole};
use std::sync::Arc;

/// Platform-neutral decoded RGBA8 frame (WASM- and native-compatible).
/// Used for both straight RGBA8 `SharedMedia` frames and premultiplied RGBA8 `PatchKind::Blend` images.
#[derive(Clone, Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<image::RgbaImage> for RgbaFrame {
    fn from(img: image::RgbaImage) -> Self {
        let (width, height) = img.dimensions();
        Self { width, height, rgba: img.into_raw() }
    }
}

/// Platform-neutral decoded Gray8 (`L8`) coverage mask frame (WASM- and native-compatible).
#[derive(Clone, Debug)]
pub struct GrayFrame {
    pub width: u32,
    pub height: u32,
    pub gray: Vec<u8>,
}

/// Decoded patch blob resolved by `(AssetHash, PatchAssetRole)`.
#[derive(Clone, Debug)]
pub enum DecodedPatchAsset {
    Rgba(Arc<RgbaFrame>),
    Gray(Arc<GrayFrame>),
}

/// Thread-safe callback type resolving decoded `RasterPatch` blobs.
pub type PatchAssetResolver<'a> = dyn Fn(AssetHash, PatchAssetRole) -> Result<Option<DecodedPatchAsset>> + Sync + 'a;

/// Decode and validate a bounded premultiplied RGBA8 PNG blob for `PatchKind::Blend`.
pub fn decode_patch_rgba8_png(bytes: &[u8], expected_w: u32, expected_h: u32) -> Result<RgbaFrame> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_RGBA_BYTES {
        return Err(err("Patch RGBA8 PNG exceeds size bounds"));
    }
    if expected_w == 0 || expected_h == 0 || expected_w > MAX_PATCH_SIDE || expected_h > MAX_PATCH_SIDE {
        return Err(err("Patch RGBA8 dimensions out of bounds"));
    }
    let opts = DecodeOptions {
        limits: CodecLimits {
            max_width: expected_w,
            max_height: expected_h,
            max_pixels: u64::from(expected_w).saturating_mul(u64::from(expected_h)),
            max_alloc: 32 * 1024 * 1024,
        },
        ..Default::default()
    };
    let img = photocraft_codecs::decode_as_with(Format::Png, bytes, &opts).map_err(|e| err(format!("Invalid patch RGBA8 PNG: {e}")))?;
    if img.width() != expected_w || img.height() != expected_h || img.layout() != ChannelLayout::Rgba || img.sample_type() != SampleType::U8 {
        return Err(err("Patch RGBA8 PNG format or dimensions mismatch"));
    }
    let raw = img.as_u8().ok_or_else(|| err("Patch RGBA8 PNG is not 8-bit"))?;
    let expected_len =
        (expected_w as usize).checked_mul(expected_h as usize).and_then(|n| n.checked_mul(4)).ok_or_else(|| err("Patch RGBA8 length overflow"))?;
    if raw.len() != expected_len {
        return Err(err("Patch RGBA8 PNG byte length mismatch"));
    }
    Ok(RgbaFrame { width: expected_w, height: expected_h, rgba: raw.to_vec() })
}

/// Decode and validate a bounded Gray8 (`L8`) PNG coverage mask for `PatchKind::Blend` or `PatchKind::Fill`.
pub fn decode_patch_gray8_png(bytes: &[u8], expected_w: u32, expected_h: u32) -> Result<GrayFrame> {
    if bytes.is_empty() || bytes.len() as u64 > MAX_PATCH_MASK_BYTES {
        return Err(err("Patch Gray8 PNG exceeds size bounds"));
    }
    if expected_w == 0 || expected_h == 0 || expected_w > MAX_PATCH_SIDE || expected_h > MAX_PATCH_SIDE {
        return Err(err("Patch Gray8 dimensions out of bounds"));
    }
    let opts = DecodeOptions {
        limits: CodecLimits {
            max_width: expected_w,
            max_height: expected_h,
            max_pixels: u64::from(expected_w).saturating_mul(u64::from(expected_h)),
            max_alloc: 16 * 1024 * 1024,
        },
        ..Default::default()
    };
    let img = photocraft_codecs::decode_as_with(Format::Png, bytes, &opts).map_err(|e| err(format!("Invalid patch Gray8 PNG: {e}")))?;
    if img.width() != expected_w || img.height() != expected_h || img.layout() != ChannelLayout::Gray || img.sample_type() != SampleType::U8 {
        return Err(err("Patch Gray8 PNG format or dimensions mismatch"));
    }
    let raw = img.as_u8().ok_or_else(|| err("Patch Gray8 PNG is not 8-bit"))?;
    let expected_len = (expected_w as usize).checked_mul(expected_h as usize).ok_or_else(|| err("Patch Gray8 length overflow"))?;
    if raw.len() != expected_len {
        return Err(err("Patch Gray8 PNG byte length mismatch"));
    }
    Ok(GrayFrame { width: expected_w, height: expected_h, gray: raw.to_vec() })
}

/// Decode any patch blob according to its expected [`PatchAssetRole`] (WASM- and native-safe).
pub fn decode_patch_asset_png(bytes: &[u8], expected_w: u32, expected_h: u32, role: PatchAssetRole) -> Result<DecodedPatchAsset> {
    match role {
        PatchAssetRole::Rgba8 => Ok(DecodedPatchAsset::Rgba(Arc::new(decode_patch_rgba8_png(bytes, expected_w, expected_h)?))),
        PatchAssetRole::Gray8 => Ok(DecodedPatchAsset::Gray(Arc::new(decode_patch_gray8_png(bytes, expected_w, expected_h)?))),
    }
}
