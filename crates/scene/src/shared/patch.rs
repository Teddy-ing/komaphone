//! Immutable raster patches (color-smudge / blender results and flood-fill masks)
//! anchored in exact region-local coordinates and composited on a shared canvas layer.
use serde::{Deserialize, Serialize};

use super::media::AssetHash;
use super::{DeviceId, Error, PatchId, Result};
use crate::{CanvasId, LAYER_COUNT, OwnerId, RegionKey, Srgba, coordinates};

pub const MAX_PATCH_SIDE: u32 = 2048;
pub const MAX_PATCH_RGBA_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_PATCH_MASK_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PATCH_LOCAL_SIZE: f64 = 8192.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PatchAssetRole {
    /// Lossless RGBA8 PNG (`Blend.asset`).
    Rgba8,
    /// Lossless Gray8 (`L8`) PNG (`Blend.mask_asset` or `Fill.mask_asset`).
    Gray8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PatchKind {
    Blend { asset: AssetHash, byte_len: u64, mask_asset: AssetHash, mask_byte_len: u64 },
    Fill { color: Srgba, mask_asset: AssetHash, mask_byte_len: u64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RasterPatch {
    pub id: PatchId,
    pub canvas: CanvasId,
    pub owner: OwnerId,
    #[serde(default, skip_serializing_if = "crate::is_zero_u8")]
    pub layer: u8,
    pub anchor: RegionKey,
    pub offset: [f64; 2],
    pub width: f64,
    pub height: f64,
    pub pixel_w: u32,
    pub pixel_h: u32,
    pub kind: PatchKind,
    #[serde(default, skip_serializing_if = "crate::is_false")]
    pub preserve_alpha: bool,
}

impl RasterPatch {
    pub fn validate(&self) -> Result<()> {
        if usize::from(self.layer) >= LAYER_COUNT {
            return Err(Error::Invalid("patch layer"));
        }
        coordinates::region_span(self.anchor.depth)?;
        coordinates::point(&self.anchor, self.offset)?;
        if !self.width.is_finite()
            || !self.height.is_finite()
            || self.width <= 0.0
            || self.height <= 0.0
            || self.width > MAX_PATCH_LOCAL_SIZE
            || self.height > MAX_PATCH_LOCAL_SIZE
        {
            return Err(Error::Invalid("patch placement size"));
        }
        coordinates::point(&self.anchor, [self.offset[0] + self.width, self.offset[1] + self.height])?;
        if self.pixel_w == 0 || self.pixel_h == 0 || self.pixel_w > MAX_PATCH_SIDE || self.pixel_h > MAX_PATCH_SIDE {
            return Err(Error::Limit("patch pixel dimensions"));
        }
        match &self.kind {
            PatchKind::Blend { asset, byte_len, mask_asset, mask_byte_len } => {
                AssetHash::new(asset.as_str())?;
                AssetHash::new(mask_asset.as_str())?;
                if asset == mask_asset {
                    return Err(Error::Invalid("blend patch asset and mask hash must differ"));
                }
                if *byte_len == 0 || *byte_len > MAX_PATCH_RGBA_BYTES || *mask_byte_len == 0 || *mask_byte_len > MAX_PATCH_MASK_BYTES {
                    return Err(Error::Limit("patch asset bytes"));
                }
            }
            PatchKind::Fill { color, mask_asset, mask_byte_len } => {
                AssetHash::new(mask_asset.as_str())?;
                if color.rgba.iter().any(|n| !n.is_finite() || !(0.0..=1.0).contains(n)) {
                    return Err(Error::Invalid("patch fill color"));
                }
                if *mask_byte_len == 0 || *mask_byte_len > MAX_PATCH_MASK_BYTES {
                    return Err(Error::Limit("patch mask bytes"));
                }
            }
        }
        Ok(())
    }

    /// Returns all content-addressed `(hash, byte_len)` blobs required to render this patch:
    /// `[asset, mask_asset]` for `Blend`, and `[mask_asset]` for `Fill`.
    pub fn asset_hashes(&self) -> Vec<(AssetHash, u64)> {
        match &self.kind {
            PatchKind::Blend { asset, byte_len, mask_asset, mask_byte_len } => {
                vec![(*asset, *byte_len), (*mask_asset, *mask_byte_len)]
            }
            PatchKind::Fill { mask_asset, mask_byte_len, .. } => {
                vec![(*mask_asset, *mask_byte_len)]
            }
        }
    }

    /// Returns `(hash, byte_len, expected_png_role)` for every blob referenced by this patch.
    pub fn typed_assets(&self) -> Vec<(AssetHash, u64, PatchAssetRole)> {
        match &self.kind {
            PatchKind::Blend { asset, byte_len, mask_asset, mask_byte_len } => {
                vec![(*asset, *byte_len, PatchAssetRole::Rgba8), (*mask_asset, *mask_byte_len, PatchAssetRole::Gray8)]
            }
            PatchKind::Fill { mask_asset, mask_byte_len, .. } => {
                vec![(*mask_asset, *mask_byte_len, PatchAssetRole::Gray8)]
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedPatch {
    pub patch: RasterPatch,
    pub device: DeviceId,
    pub visible: bool,
    pub created_revision: u64,
    pub changed_revision: u64,
}
