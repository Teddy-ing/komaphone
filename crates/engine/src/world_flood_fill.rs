//! Bounded, deterministic, WASM-safe flood fill (Paint Bucket) and patch PNG/placement
//! helpers for shared canvases.
use std::collections::VecDeque;

use photocraft_codecs::{ChannelLayout, EncodeOptions, Format, Image};
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::patch::{MAX_PATCH_MASK_BYTES, MAX_PATCH_RGBA_BYTES, MAX_PATCH_SIDE, PatchKind, RasterPatch};
use photocraft_scene::shared::{LAYER_COUNT, PatchId};
use photocraft_scene::spatial::WorldRect;
use photocraft_scene::{CanvasId, OwnerId, RegionKey, Srgba, Viewport, Wide, coordinates};
use serde::{Deserialize, Serialize};

use crate::{EngineError, Result};

fn error(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}
fn other(message: impl std::fmt::Display) -> EngineError {
    error(message.to_string())
}

/// A validated raster patch paired with its content-addressed PNG blobs.
pub type EncodedPatch = (RasterPatch, Vec<(AssetHash, Vec<u8>)>);

/// Options controlling bounded shared-canvas flood fill (Paint Bucket).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FloodFillOptions {
    /// Maximum per-channel difference against the seed pixel (`0..=255`).
    pub tolerance: u8,
    /// Smooth partial coverage along boundary transition pixels.
    pub anti_alias: bool,
    /// Morphological dilation radius in pixels (`0..=2`; default `0` for active-layer fills,
    /// `1` when sampling all layers so fills tuck cleanly under separate-layer lineart).
    pub expand: u8,
    /// Sample all locally visible layers instead of only the active layer.
    pub sample_all_layers: bool,
}

impl FloodFillOptions {
    /// Default expansion radius (`1 px` when sampling all layers so fills tuck under separate-layer
    /// lineart; `0 px` on same-layer fills to avoid eroding co-located ink lines).
    pub const fn default_expand(sample_all_layers: bool) -> u8 {
        if sample_all_layers { 1 } else { 0 }
    }

    /// Construct default options tuned for `sample_all_layers`.
    pub const fn for_sample_mode(sample_all_layers: bool) -> Self {
        Self { tolerance: 32, anti_alias: true, expand: Self::default_expand(sample_all_layers), sample_all_layers }
    }
}

impl Default for FloodFillOptions {
    fn default() -> Self {
        Self::for_sample_mode(false)
    }
}

/// Outcome of running [`flood_fill_rgba8`] on a bounded capture buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FloodFillOutcome {
    /// Closed region filled and tightly cropped to `[x0, y0, x1, y1]`.
    Filled { bbox: [u32; 4], mask_gray8: Vec<u8>, width: u32, height: u32 },
    /// Flood fill touched an outer boundary pixel of the captured viewport (`x == 0 || y == 0 || x == w - 1 || y == h - 1`).
    Unclosed,
    /// No pixels were filled.
    Empty,
}

#[inline]
fn premul_channel(c: u8, a: u8) -> u8 {
    ((u16::from(c) * u16::from(a) + 127) / 255) as u8
}

#[inline]
fn rgba_distance(seed: [u8; 4], px: [u8; 4]) -> u8 {
    if seed[3] == 0 && px[3] == 0 {
        return 0;
    }
    let sr = premul_channel(seed[0], seed[3]);
    let sg = premul_channel(seed[1], seed[3]);
    let sb = premul_channel(seed[2], seed[3]);
    let pr = premul_channel(px[0], px[3]);
    let pg = premul_channel(px[1], px[3]);
    let pb = premul_channel(px[2], px[3]);
    sr.abs_diff(pr).max(sg.abs_diff(pg)).max(sb.abs_diff(pb)).max(seed[3].abs_diff(px[3]))
}

#[inline]
fn pixel_at(rgba: &[u8], idx: usize) -> [u8; 4] {
    let off = idx.saturating_mul(4);
    [
        rgba.get(off).copied().unwrap_or(0),
        rgba.get(off + 1).copied().unwrap_or(0),
        rgba.get(off + 2).copied().unwrap_or(0),
        rgba.get(off + 3).copied().unwrap_or(0),
    ]
}

/// Pure, deterministic 4-connected contiguous tolerance flood fill on a bounded
/// straight RGBA8 buffer (`1..=2048` on each side).
///
/// If the fill reaches ANY outer boundary pixel (`x == 0 || y == 0 || x == width - 1 || y == height - 1`),
/// this aborts immediately and returns [`FloodFillOutcome::Unclosed`].
pub fn flood_fill_rgba8(rgba: &[u8], width: u32, height: u32, seed_x: u32, seed_y: u32, options: FloodFillOptions) -> Result<FloodFillOutcome> {
    flood_fill_rgba8_with_alpha_lock(rgba, None, width, height, seed_x, seed_y, options, false)
}

/// [`flood_fill_rgba8`] with Lock Transparent Pixels support.
///
/// When `lock_alpha` is `true`, validates that `layer_rgba` (or `rgba` when `layer_rgba` is
/// `None`) has non-zero alpha at `(seed_x, seed_y)` — returning
/// `Err("Transparent pixels are locked on this layer")` if alpha is 0 — confines the fill to
/// inked pixels of layer L, and multiplies the generated `mask_gray8` by layer L's alpha before
/// cropping so the resulting bounding box stays tight.
#[allow(clippy::too_many_arguments)]
pub fn flood_fill_rgba8_with_alpha_lock(
    rgba: &[u8],
    layer_rgba: Option<&[u8]>,
    width: u32,
    height: u32,
    seed_x: u32,
    seed_y: u32,
    options: FloodFillOptions,
    lock_alpha: bool,
) -> Result<FloodFillOutcome> {
    if width == 0 || height == 0 || width > MAX_PATCH_SIDE || height > MAX_PATCH_SIDE {
        return Err(error("Flood fill capture dimensions must be between 1 and 2048 pixels"));
    }
    let w = width as usize;
    let h = height as usize;
    let count = w.checked_mul(h).ok_or_else(|| error("Flood fill pixel count overflow"))?;
    let expected_bytes = count.checked_mul(4).ok_or_else(|| error("Flood fill byte length overflow"))?;
    if rgba.len() != expected_bytes {
        return Err(error("Flood fill RGBA8 buffer length does not match dimensions"));
    }
    if let Some(layer_buf) = layer_rgba
        && layer_buf.len() != expected_bytes
    {
        return Err(error("Flood fill layer alpha RGBA8 buffer length does not match dimensions"));
    }
    if seed_x >= width || seed_y >= height {
        return Err(error("Flood fill seed point is outside the captured viewport"));
    }
    let seed_idx = seed_y as usize * w + seed_x as usize;
    let alpha_buf = if lock_alpha { Some(layer_rgba.unwrap_or(rgba)) } else { None };
    if let Some(abuf) = alpha_buf
        && pixel_at(abuf, seed_idx)[3] == 0
    {
        return Err(error("Transparent pixels are locked on this layer"));
    }
    // Any seed directly on the outer edge leaks immediately.
    if seed_x == 0 || seed_y == 0 || seed_x == width - 1 || seed_y == height - 1 {
        return Ok(FloodFillOutcome::Unclosed);
    }

    let seed = pixel_at(rgba, seed_idx);
    let tol = options.tolerance;

    let mut visited = vec![0u8; count];
    let mut queue = VecDeque::new();
    if let Some(slot) = visited.get_mut(seed_idx) {
        *slot = 1;
    }
    queue.push_back((seed_x, seed_y));

    let mut min_x = seed_x;
    let mut min_y = seed_y;
    let mut max_x = seed_x;
    let mut max_y = seed_y;

    while let Some((x, y)) = queue.pop_front() {
        if x == 0 || y == 0 || x == width - 1 || y == height - 1 {
            return Ok(FloodFillOutcome::Unclosed);
        }
        let neighbors = [(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)];
        for (nx, ny) in neighbors {
            let ni = ny as usize * w + nx as usize;
            if visited.get(ni).copied().unwrap_or(1) != 0 {
                continue;
            }
            if let Some(abuf) = alpha_buf
                && pixel_at(abuf, ni)[3] == 0
            {
                continue;
            }
            if rgba_distance(seed, pixel_at(rgba, ni)) <= tol {
                if nx == 0 || ny == 0 || nx == width - 1 || ny == height - 1 {
                    return Ok(FloodFillOutcome::Unclosed);
                }
                if let Some(slot) = visited.get_mut(ni) {
                    *slot = 1;
                }
                min_x = min_x.min(nx);
                min_y = min_y.min(ny);
                max_x = max_x.max(nx);
                max_y = max_y.max(ny);
                queue.push_back((nx, ny));
            }
        }
    }

    let expand = options.expand.min(2);
    let pad = u32::from(expand).saturating_add(u32::from(options.anti_alias));
    let work_x0 = min_x.saturating_sub(pad);
    let work_y0 = min_y.saturating_sub(pad);
    let work_x1 = max_x.saturating_add(pad + 1).min(width);
    let work_y1 = max_y.saturating_add(pad + 1).min(height);
    let work_w = (work_x1 - work_x0) as usize;
    let work_h = (work_y1 - work_y0) as usize;
    let work_len = work_w.checked_mul(work_h).ok_or_else(|| error("Flood fill work rect overflow"))?;

    let mut core = vec![0u8; work_len];
    for y in min_y..=max_y {
        let src_row = y as usize * w;
        let dst_row = (y - work_y0) as usize * work_w;
        for x in min_x..=max_x {
            if visited.get(src_row + x as usize).copied().unwrap_or(0) != 0
                && let Some(slot) = core.get_mut(dst_row + (x - work_x0) as usize)
            {
                *slot = 1;
            }
        }
    }

    let expanded = dilate_binary_mask(&core, work_w, work_h, expand);
    let mut work_mask = build_coverage_mask(&expanded, work_w, work_h, work_x0, work_y0, rgba, w, seed, tol, options.anti_alias);
    if let Some(abuf) = alpha_buf {
        for wy in 0..work_h {
            let gy = work_y0 as usize + wy;
            let row = wy * work_w;
            for wx in 0..work_w {
                if let Some(slot) = work_mask.get_mut(row + wx)
                    && *slot > 0
                {
                    let gx = work_x0 as usize + wx;
                    let la = pixel_at(abuf, gy * w + gx)[3];
                    *slot = ((u16::from(*slot) * u16::from(la) + 127) / 255) as u8;
                }
            }
        }
    }
    Ok(crop_mask_outcome(&work_mask, work_w, work_h, work_x0, work_y0))
}

fn dilate_binary_mask(core: &[u8], work_w: usize, work_h: usize, expand: u8) -> Vec<u8> {
    if expand == 0 {
        return core.to_vec();
    }
    let r = i32::from(expand);
    let max_d2 = if expand == 1 { 1 } else { r * r };
    let mut out = vec![0u8; core.len()];
    for wy in 0..work_h {
        let row = wy * work_w;
        for wx in 0..work_w {
            if (core.get(row + wx).copied().unwrap_or(0) != 0 || has_filled_in_disk(core, work_w, work_h, wx as i32, wy as i32, r, max_d2))
                && let Some(slot) = out.get_mut(row + wx)
            {
                *slot = 1;
            }
        }
    }
    out
}

fn has_filled_in_disk(core: &[u8], work_w: usize, work_h: usize, cx: i32, cy: i32, r: i32, max_d2: i32) -> bool {
    for dy in -r..=r {
        let ny = cy + dy;
        if ny < 0 || ny >= work_h as i32 {
            continue;
        }
        let nrow = ny as usize * work_w;
        for dx in -r..=r {
            if dx * dx + dy * dy > max_d2 {
                continue;
            }
            let nx = cx + dx;
            if nx >= 0 && nx < work_w as i32 && core.get(nrow + nx as usize).copied().unwrap_or(0) != 0 {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn build_coverage_mask(
    expanded: &[u8],
    work_w: usize,
    work_h: usize,
    work_x0: u32,
    work_y0: u32,
    rgba: &[u8],
    full_w: usize,
    seed: [u8; 4],
    tol: u8,
    anti_alias: bool,
) -> Vec<u8> {
    let mut work_mask = vec![0u8; expanded.len()];
    let tol_f = f32::from(tol);
    let rem_f = (255.0 - tol_f).max(1.0);
    for wy in 0..work_h {
        let row = wy * work_w;
        for wx in 0..work_w {
            let idx = row + wx;
            if expanded.get(idx).copied().unwrap_or(0) != 0 {
                if let Some(slot) = work_mask.get_mut(idx) {
                    *slot = 255;
                }
                continue;
            }
            if !anti_alias {
                continue;
            }
            let (n4, n8) = count_filled_neighbors(expanded, work_w, work_h, wx as i32, wy as i32);
            if n8 == 0 {
                continue;
            }
            let gx = work_x0 as usize + wx;
            let gy = work_y0 as usize + wy;
            let dist = f32::from(rgba_distance(seed, pixel_at(rgba, gy * full_w + gx)));
            let geom_cov = (n4 * 2 + (n8 - n4)) as f32 / 12.0;
            let color_factor = 1.0 - ((dist - tol_f).max(0.0) / rem_f).clamp(0.0, 1.0);
            let cov = (geom_cov * color_factor * 255.0).round().clamp(0.0, 254.0) as u8;
            if let Some(slot) = work_mask.get_mut(idx) {
                *slot = cov;
            }
        }
    }
    work_mask
}

fn count_filled_neighbors(expanded: &[u8], work_w: usize, work_h: usize, cx: i32, cy: i32) -> (u32, u32) {
    let mut n4 = 0u32;
    let mut n8 = 0u32;
    for dy in -1i32..=1 {
        let ny = cy + dy;
        if ny < 0 || ny >= work_h as i32 {
            continue;
        }
        let nrow = ny as usize * work_w;
        for dx in -1i32..=1 {
            if dx == 0 && dy == 0 {
                continue;
            }
            let nx = cx + dx;
            if nx >= 0 && nx < work_w as i32 && expanded.get(nrow + nx as usize).copied().unwrap_or(0) != 0 {
                n8 += 1;
                if dx == 0 || dy == 0 {
                    n4 += 1;
                }
            }
        }
    }
    (n4, n8)
}

fn crop_mask_outcome(work_mask: &[u8], work_w: usize, work_h: usize, work_x0: u32, work_y0: u32) -> FloodFillOutcome {
    let mut crop_x0 = work_w;
    let mut crop_y0 = work_h;
    let mut crop_x1 = 0usize;
    let mut crop_y1 = 0usize;
    for wy in 0..work_h {
        let row = wy * work_w;
        for wx in 0..work_w {
            if work_mask.get(row + wx).copied().unwrap_or(0) > 0 {
                crop_x0 = crop_x0.min(wx);
                crop_y0 = crop_y0.min(wy);
                crop_x1 = crop_x1.max(wx + 1);
                crop_y1 = crop_y1.max(wy + 1);
            }
        }
    }
    if crop_x0 >= crop_x1 || crop_y0 >= crop_y1 {
        return FloodFillOutcome::Empty;
    }
    let out_w = (crop_x1 - crop_x0) as u32;
    let out_h = (crop_y1 - crop_y0) as u32;
    let mut mask_gray8 = Vec::with_capacity((out_w as usize).saturating_mul(out_h as usize));
    for wy in crop_y0..crop_y1 {
        let row = wy * work_w;
        if let Some(slice) = work_mask.get(row + crop_x0..row + crop_x1) {
            mask_gray8.extend_from_slice(slice);
        }
    }
    let bbox = [work_x0 + crop_x0 as u32, work_y0 + crop_y0 as u32, work_x0 + crop_x1 as u32, work_y0 + crop_y1 as u32];
    FloodFillOutcome::Filled { bbox, mask_gray8, width: out_w, height: out_h }
}

/// Compute lowercase 64-hex SHA-256 `AssetHash` (WASM-safe).
pub fn sha256_asset_hash(bytes: &[u8]) -> Result<AssetHash> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use sha2::{Digest, Sha256};
        AssetHash::new(&format!("{:x}", Sha256::digest(bytes))).map_err(other)
    }
    #[cfg(target_arch = "wasm32")]
    {
        let digest = sha256_pure(bytes);
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        AssetHash::new(&hex).map_err(other)
    }
}

/// Pure safe Rust FIPS 180-4 SHA-256 for `wasm32` (also cross-checked against `sha2` in unit tests).
#[cfg(any(target_arch = "wasm32", test))]
fn sha256_pure(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
        0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let compress = |h: &mut [u32; 8], block: &[u8; 64]| {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let b = i * 4;
            *slot = u32::from_be_bytes([block[b], block[b + 1], block[b + 2], block[b + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    let (chunks, rem) = data.as_chunks::<64>();
    for block in chunks {
        compress(&mut h, block);
    }
    let mut pad = [0u8; 64];
    pad[..rem.len()].copy_from_slice(rem);
    pad[rem.len()] = 0x80;
    if rem.len() >= 56 {
        compress(&mut h, &pad);
        pad = [0u8; 64];
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    pad[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress(&mut h, &pad);

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Encode a canonical lossless Gray8 (`L8`) PNG and return `(png_bytes, sha256_hash)`.
pub fn encode_gray8_png(mask_gray8: &[u8], width: u32, height: u32) -> Result<(Vec<u8>, AssetHash)> {
    if width == 0 || height == 0 || width > MAX_PATCH_SIDE || height > MAX_PATCH_SIDE {
        return Err(error("Patch mask dimensions exceed 2048 × 2048"));
    }
    let img = Image::from_u8(width, height, ChannelLayout::Gray, mask_gray8.to_vec()).map_err(other)?;
    let png = photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).map_err(other)?;
    if png.is_empty() || png.len() as u64 > MAX_PATCH_MASK_BYTES {
        return Err(error("Encoded patch mask PNG exceeds the 2 MiB limit"));
    }
    let hash = sha256_asset_hash(&png)?;
    Ok((png, hash))
}

/// Encode a canonical lossless RGBA8 PNG and return `(png_bytes, sha256_hash)`.
pub fn encode_rgba8_png(rgba8: &[u8], width: u32, height: u32) -> Result<(Vec<u8>, AssetHash)> {
    if width == 0 || height == 0 || width > MAX_PATCH_SIDE || height > MAX_PATCH_SIDE {
        return Err(error("Patch RGBA dimensions exceed 2048 × 2048"));
    }
    let img = Image::from_u8(width, height, ChannelLayout::Rgba, rgba8.to_vec()).map_err(other)?;
    let png = photocraft_codecs::encode(&img, Format::Png, &EncodeOptions::default()).map_err(other)?;
    if png.is_empty() || png.len() as u64 > MAX_PATCH_RGBA_BYTES {
        return Err(error("Encoded patch RGBA PNG exceeds the 4 MiB limit"));
    }
    let hash = sha256_asset_hash(&png)?;
    Ok((png, hash))
}

/// Compute the exact world-tick rectangle covered by a capture buffer of size `(pixel_w, pixel_h)`
/// anchored at screen coordinate `capture_origin_px` under `view`.
pub fn capture_world_rect(view: &Viewport, capture_origin_px: [i32; 2], pixel_w: u32, pixel_h: u32) -> Result<WorldRect> {
    coordinates::validate_view(view).map_err(other)?;
    if pixel_w == 0 || pixel_h == 0 || pixel_w > MAX_PATCH_SIDE || pixel_h > MAX_PATCH_SIDE {
        return Err(error("Capture dimensions must be between 1 and 2048 pixels"));
    }
    let s0 = [f64::from(capture_origin_px[0]), f64::from(capture_origin_px[1])];
    let s1 = [f64::from(capture_origin_px[0]) + f64::from(pixel_w), f64::from(capture_origin_px[1]) + f64::from(pixel_h)];
    let p0 = coordinates::screen_to_point(view, s0).map_err(other)?;
    let p1 = coordinates::screen_to_point(view, s1).map_err(other)?;
    if p1.x.0 <= p0.x.0 || p1.y.0 <= p0.y.0 {
        return Err(error("Capture rectangle collapsed to zero world area"));
    }
    Ok(WorldRect::new(p0.x.0, p0.y.0, p1.x.0, p1.y.0))
}

/// Compute exact region-local `(anchor, offset, width, height)` for a cropped pixel bbox
/// `[x0, y0, x1, y1]` inside a capture buffer starting at `capture_origin_px` under `view`.
pub fn placement_from_capture_bbox(view: &Viewport, capture_origin_px: [i32; 2], bbox: [u32; 4]) -> Result<(RegionKey, [f64; 2], f64, f64)> {
    coordinates::validate_view(view).map_err(other)?;
    if bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
        return Err(error("Patch bounding box is empty"));
    }
    let s0 = [f64::from(capture_origin_px[0]) + f64::from(bbox[0]), f64::from(capture_origin_px[1]) + f64::from(bbox[1])];
    let s1 = [f64::from(capture_origin_px[0]) + f64::from(bbox[2]), f64::from(capture_origin_px[1]) + f64::from(bbox[3])];
    let p0 = coordinates::screen_to_point(view, s0).map_err(other)?;
    let p1 = coordinates::screen_to_point(view, s1).map_err(other)?;
    let depth = view.camera.region.depth;
    let span = coordinates::region_span(depth).map_err(other)?;
    let unit = coordinates::local_unit(depth).map_err(other)? as f64;
    let anchor = RegionKey { depth, x: Wide(p0.x.0.div_euclid(span)), y: Wide(p0.y.0.div_euclid(span)) };
    let offset = coordinates::local_at(&anchor, p0).map_err(other)?;
    let width = (p1.x.0 - p0.x.0) as f64 / unit;
    let height = (p1.y.0 - p0.y.0) as f64 / unit;
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Err(error("Patch world placement size is invalid"));
    }
    Ok((anchor, offset, width, height))
}

/// Build a validated `PatchKind::Fill` [`RasterPatch`] and its encoded Gray8 PNG blob
/// from a cropped flood-fill result.
#[allow(clippy::too_many_arguments)]
pub fn build_fill_patch(
    id: PatchId,
    canvas: CanvasId,
    owner: OwnerId,
    layer: u8,
    color: Srgba,
    view: &Viewport,
    capture_origin_px: [i32; 2],
    bbox: [u32; 4],
    mask_gray8: &[u8],
) -> Result<EncodedPatch> {
    build_fill_patch_with_preserve_alpha(id, canvas, owner, layer, color, view, capture_origin_px, bbox, mask_gray8, false)
}

/// Build a validated `PatchKind::Fill` [`RasterPatch`] with explicit `preserve_alpha`.
#[allow(clippy::too_many_arguments)]
pub fn build_fill_patch_with_preserve_alpha(
    id: PatchId,
    canvas: CanvasId,
    owner: OwnerId,
    layer: u8,
    color: Srgba,
    view: &Viewport,
    capture_origin_px: [i32; 2],
    bbox: [u32; 4],
    mask_gray8: &[u8],
    preserve_alpha: bool,
) -> Result<EncodedPatch> {
    if usize::from(layer) >= LAYER_COUNT {
        return Err(error("Layer index must be between 0 and 7"));
    }
    if bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
        return Err(error("Fill bounding box is empty"));
    }
    let pixel_w = bbox[2] - bbox[0];
    let pixel_h = bbox[3] - bbox[1];
    let (mask_png, mask_hash) = encode_gray8_png(mask_gray8, pixel_w, pixel_h)?;
    let (anchor, offset, width, height) = placement_from_capture_bbox(view, capture_origin_px, bbox)?;
    let patch = RasterPatch {
        id,
        canvas,
        owner,
        layer,
        anchor,
        offset,
        width,
        height,
        pixel_w,
        pixel_h,
        kind: PatchKind::Fill { color, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha,
    };
    patch.validate().map_err(other)?;
    Ok((patch, vec![(mask_hash, mask_png)]))
}

/// Output of [`flood_fill_world_layer`]: `(encoded_patch, bbox, width, height)`.
#[cfg(not(target_arch = "wasm32"))]
pub type WorldFloodFillOutput = (EncodedPatch, [u32; 4], u32, u32);

/// End-to-end bounded shared-canvas flood fill reading `world.layers[layer].lock_alpha` internally.
///
/// When `lock_alpha` is active on `layer`:
/// - Captures layer `layer`'s straight alpha buffer if `options.sample_all_layers == true`.
/// - Returns `Err("Transparent pixels are locked on this layer")` if layer `layer` has alpha 0 at `(seed_x, seed_y)`.
/// - Multiplies `mask_gray8` by layer `layer`'s alpha before cropping so `bbox` stays tight.
/// - Stamps `patch.preserve_alpha = true`.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn flood_fill_world_layer(
    renderer: &mut crate::world_media::WorldRenderer,
    id: PatchId,
    owner: OwnerId,
    layer: u8,
    hidden_layers: u8,
    view: &Viewport,
    seed_x: u32,
    seed_y: u32,
    color: Srgba,
    options: FloodFillOptions,
    resolve: &mut dyn FnMut(&photocraft_scene::shared::media::MediaFrame) -> Result<Vec<u8>>,
) -> Result<Option<WorldFloodFillOutput>> {
    let layer_meta = renderer.world().layers.get(usize::from(layer)).ok_or_else(|| error("Layer index must be between 0 and 7"))?;
    let lock_alpha = layer_meta.lock_alpha;
    let canvas = renderer.world().canvas;
    let (layer_mask, opaque_paper, apply_layer_opacity) = if options.sample_all_layers { (!hidden_layers, true, true) } else { (1u8 << layer, false, false) };
    let rgba = renderer.render_capture_rgba(view, 0, layer_mask, opaque_paper, apply_layer_opacity, resolve)?;
    let layer_rgba =
        if lock_alpha && options.sample_all_layers { Some(renderer.render_capture_rgba(view, 0, 1u8 << layer, false, false, resolve)?) } else { None };
    match flood_fill_rgba8_with_alpha_lock(&rgba, layer_rgba.as_deref(), view.width, view.height, seed_x, seed_y, options, lock_alpha)? {
        FloodFillOutcome::Unclosed => Err(error("Area isn't closed on screen")),
        FloodFillOutcome::Empty => Ok(None),
        FloodFillOutcome::Filled { bbox, mask_gray8, width, height } => {
            let encoded = build_fill_patch_with_preserve_alpha(id, canvas, owner, layer, color, view, [0, 0], bbox, &mask_gray8, lock_alpha)?;
            Ok(Some((encoded, bbox, width, height)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_sha256_matches_sha2_crate_across_lengths() {
        use sha2::{Digest, Sha256};
        for len in [0usize, 1, 3, 55, 56, 63, 64, 65, 128, 1024] {
            let data: Vec<u8> = (0..len).map(|i| ((i * 37 + 13) & 0xFF) as u8).collect();
            let pure = sha256_pure(&data);
            let expected = Sha256::digest(&data);
            assert_eq!(pure.as_slice(), expected.as_slice(), "SHA-256 mismatch at len={len}");
        }
    }

    #[test]
    fn flood_fill_default_tolerance_is_32_and_expand_1_is_circular() {
        let defaults = FloodFillOptions::default();
        assert_eq!(defaults.tolerance, 32);
        assert!(defaults.anti_alias);
        assert_eq!(defaults.expand, 0);
        assert!(!defaults.sample_all_layers);

        // 1. Default tolerance (32) accepts per-channel diff <= 32 and stops at diff == 33.
        let w = 11u32;
        let h = 11u32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        // Fill interior [1..10, 1..10] with diff=32 from white, except outer 1-px black border
        // and a vertical divider at x=7 with diff=33 from white.
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                    buf[off..off + 4].copy_from_slice(&[0, 0, 0, 255]);
                } else if x == 7 {
                    buf[off..off + 4].copy_from_slice(&[222, 255, 255, 255]); // diff = 33
                } else if x >= 4 {
                    buf[off..off + 4].copy_from_slice(&[223, 255, 255, 255]); // diff = 32
                } else {
                    buf[off..off + 4].copy_from_slice(&[255, 255, 255, 255]); // seed = 255
                }
            }
        }
        let outcome = flood_fill_rgba8(&buf, w, h, 2, 5, FloodFillOptions { expand: 0, anti_alias: false, ..FloodFillOptions::default() }).unwrap();
        let FloodFillOutcome::Filled { bbox, .. } = outcome else {
            panic!("expected closed fill with default tolerance 32");
        };
        assert_eq!(bbox, [1, 1, 7, 10], "default tolerance 32 must include diff=32 (x=4..=6) and stop at diff=33 (x=7)");

        // 2. expand = 1 uses 4-connected circular disk (max_d2 = 1): zero diagonal square corners.
        let sw = 9u32;
        let sh = 9u32;
        let mut single = vec![0u8; (sw * sh * 4) as usize];
        for px in single.as_chunks_mut::<4>().0 {
            *px = [0, 0, 0, 255];
        }
        let center_off = ((4 * sw + 4) * 4) as usize;
        single[center_off..center_off + 4].copy_from_slice(&[255, 255, 255, 255]);

        let out1 = flood_fill_rgba8(&single, sw, sh, 4, 4, FloodFillOptions { tolerance: 0, anti_alias: false, expand: 1, sample_all_layers: true }).unwrap();
        let FloodFillOutcome::Filled { bbox: b1, mask_gray8: m1, width: w1, height: h1 } = out1 else {
            panic!("expected single-pixel expand=1 fill");
        };
        assert_eq!(b1, [3, 3, 6, 6]);
        assert_eq!((w1, h1), (3, 3));
        assert_eq!(m1, vec![0, 255, 0, 255, 255, 255, 0, 255, 0], "expand=1 must be 4-connected diamond with zero diagonal corners");

        // 3. expand = 2 uses clean Euclidean r*r=4 circular disk.
        let out2 = flood_fill_rgba8(&single, sw, sh, 4, 4, FloodFillOptions { tolerance: 0, anti_alias: false, expand: 2, sample_all_layers: true }).unwrap();
        let FloodFillOutcome::Filled { bbox: b2, mask_gray8: m2, width: w2, height: h2 } = out2 else {
            panic!("expected single-pixel expand=2 fill");
        };
        assert_eq!(b2, [2, 2, 7, 7]);
        assert_eq!((w2, h2), (5, 5));
        assert_eq!(
            m2,
            vec![
                0, 0, 255, 0, 0, // dy = -2
                0, 255, 255, 255, 0, // dy = -1
                255, 255, 255, 255, 255, // dy = 0
                0, 255, 255, 255, 0, // dy = +1
                0, 0, 255, 0, 0, // dy = +2
            ],
            "expand=2 must follow Euclidean r*r=4 disk"
        );
    }

    #[test]
    fn flood_fill_color_factor_floor_zero_and_same_layer_default_expand_zero() {
        assert_eq!(FloodFillOptions::default_expand(false), 0, "same-layer fill must default expand to 0 px");
        assert_eq!(FloodFillOptions::default_expand(true), 1, "all-layers fill keeps default expand 1 px");
        assert_eq!(FloodFillOptions::for_sample_mode(false).expand, 0);

        // White interior surrounded by pure-black (dist=255) 1-px border: with expand=0 and anti_alias=true,
        // `color_factor` floor 0.0 must assign 0 coverage on pure-black ink pixels while still giving partial
        // coverage on a mid-gray (dist=127) border pixel.
        let w = 9u32;
        let h = 9u32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let px = if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                    [0, 0, 0, 255]
                } else if x == 2 || y == 2 || x == 6 || y == 6 {
                    if x == 2 && y == 4 { [128, 128, 128, 255] } else { [0, 0, 0, 255] }
                } else {
                    [255, 255, 255, 255]
                };
                buf[off..off + 4].copy_from_slice(&px);
            }
        }
        let out = flood_fill_rgba8(&buf, w, h, 4, 4, FloodFillOptions { tolerance: 10, anti_alias: true, expand: 0, sample_all_layers: false }).unwrap();
        let FloodFillOutcome::Filled { bbox, mask_gray8, width, .. } = out else {
            panic!("expected closed fill");
        };
        let mask_at = |x: u32, y: u32| -> u8 {
            if x < bbox[0] || x >= bbox[2] || y < bbox[1] || y >= bbox[3] { 0 } else { mask_gray8[((y - bbox[1]) * width + (x - bbox[0])) as usize] }
        };
        assert_eq!(mask_at(6, 4), 0, "pure-black ink border must not receive partial AA halo (color_factor floor 0.0)");
        let gray_cov = mask_at(2, 4);
        assert!(gray_cov > 0 && gray_cov < 255, "mid-gray antialiased border should retain partial coverage, got {gray_cov}");
    }

    #[test]
    fn ew23_09_premultiplied_rgba_distance_eliminates_transparent_aa_fringe_cliff() {
        // 1. Alpha=1/255 red anti-aliased fringe against transparent seed has premul dist <= 2 (not 250).
        let fringe_dist = rgba_distance([0, 0, 0, 0], [250, 0, 0, 1]);
        assert!(fringe_dist <= 2, "premultiplied distance to alpha=1 fringe must be <= 2, got {fringe_dist}");
        assert_eq!(rgba_distance([0, 0, 0, 0], [255, 128, 64, 0]), 0, "fully transparent pixels match with distance 0");

        // 2. Opaque-to-opaque color distance is unchanged.
        assert_eq!(rgba_distance([255, 255, 255, 255], [223, 255, 255, 255]), 32);
        assert_eq!(rgba_distance([255, 255, 255, 255], [222, 255, 255, 255]), 33);
        assert_eq!(rgba_distance([10, 20, 30, 255], [210, 50, 10, 255]), 200);

        // 3. Filling inside an anti-aliased red ellipse on a transparent layer at default Tolerance=32,
        //    Expand=0 px fills cleanly into low-alpha inner fringe pixels without leaking outside opaque walls.
        let w = 65u32;
        let h = 65u32;
        let cx = 32.0_f32;
        let cy = 32.0_f32;
        let rx = 20.0_f32;
        let ry = 16.0_f32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut low_alpha_fringe_coords = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let dx = (x as f32 - cx) / rx;
                let dy = (y as f32 - cy) / ry;
                let r = (dx * dx + dy * dy).sqrt();
                // Thick opaque stroke ring centered at r == 1.0 with smooth inner/outer AA falloff.
                let ring_dist = (r - 1.0).abs();
                let alpha = if ring_dist <= 0.14 {
                    255u8
                } else if ring_dist <= 0.40 {
                    let t = 1.0 - (ring_dist - 0.14) / 0.26;
                    (t * 255.0).round().clamp(1.0, 254.0) as u8
                } else {
                    0u8
                };
                if alpha > 0 {
                    let off = ((y * w + x) * 4) as usize;
                    buf[off..off + 4].copy_from_slice(&[250, 0, 0, alpha]);
                    if r < 1.0 && alpha <= 24 {
                        low_alpha_fringe_coords.push((x, y));
                    }
                }
            }
        }
        assert!(!low_alpha_fringe_coords.is_empty(), "fixture must include low-alpha inner fringe pixels");

        let outcome = flood_fill_rgba8(&buf, w, h, 32, 32, FloodFillOptions::default()).unwrap();
        let FloodFillOutcome::Filled { bbox, mask_gray8, width, .. } = outcome else {
            panic!("expected closed fill inside AA red ellipse, got {outcome:?}");
        };
        assert!(bbox[0] > 0 && bbox[1] > 0 && bbox[2] < w && bbox[3] < h, "fill must not leak outside opaque ellipse wall: {bbox:?}");
        let mask_at = |x: u32, y: u32| -> u8 {
            if x < bbox[0] || x >= bbox[2] || y < bbox[1] || y >= bbox[3] { 0 } else { mask_gray8[((y - bbox[1]) * width + (x - bbox[0])) as usize] }
        };
        for &(fx, fy) in &low_alpha_fringe_coords {
            assert_eq!(mask_at(fx, fy), 255, "low-alpha inner fringe pixel ({fx}, {fy}) must be cleanly filled without halo gap");
        }
    }
}
