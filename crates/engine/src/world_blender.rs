//! Live streaming Color Smudge / Blender session wrapper for shared canvases (WASM-safe).
//!
//! Wraps [`photocraft_paint::SmudgeSession`] over a bounded viewport capture, incrementally
//! derives a zero-seam [`LiveBlendPreview`] for tiled rendering on every pointer move, and
//! extracts a tightly cropped, validated `PatchKind::Blend` [`RasterPatch`] + PNG blobs on finish.
use std::sync::Arc;

use photocraft_geom::Rect;
use photocraft_paint::{BrushSettings, MAX_BRUSH_SIZE, SmudgeCanvas, SmudgeSession, SmudgeSettings, StrokePoint};
use photocraft_scene::shared::media::AssetHash;
use photocraft_scene::shared::patch::{MAX_PATCH_SIDE, PatchKind, RasterPatch};
use photocraft_scene::shared::{LAYER_COUNT, PatchId};
use photocraft_scene::spatial::WorldRect;
use photocraft_scene::{CanvasId, OwnerId, Viewport, coordinates};

use crate::world_flood_fill::{EncodedPatch, capture_world_rect, encode_gray8_png, encode_rgba8_png, placement_from_capture_bbox};
use crate::world_tiles::{GrayFrame, LiveBlendPreview, RgbaFrame};
use crate::{EngineError, Result};

mod worker;
pub use worker::{AsyncBlenderRequest, AsyncBlenderStatus, AsyncWorldBlender, BlenderAssetResolver};

fn error(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}
fn other(message: impl std::fmt::Display) -> EngineError {
    error(message.to_string())
}

/// HiDPI-scaled capture geometry for a shared-canvas Blender session.
///
/// Scales physical capture pixel dimensions by `pixels_per_point` (clamped per axis to
/// `MAX_PATCH_SIDE = 2048`) and scales `capture_view.camera.zoom` by the isotropic
/// `effective_scale` so texel density increases 1:1 with HiDPI displays without widening FOV.
#[derive(Clone, Debug, PartialEq)]
pub struct BlenderCaptureSpec {
    pub logical_view: Viewport,
    pub capture_view: Viewport,
    pub capture_origin_px: [i32; 2],
    pub pixel_w: u32,
    pub pixel_h: u32,
    pub effective_scale: f64,
}

impl BlenderCaptureSpec {
    pub fn from_viewport(logical_view: &Viewport, pixels_per_point: f32) -> Result<Self> {
        coordinates::validate_view(logical_view).map_err(other)?;
        let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 { f64::from(pixels_per_point).clamp(0.25, 8.0) } else { 1.0 };
        let max_logical_w = (f64::from(MAX_PATCH_SIDE) / ppp).floor().max(1.0) as u32;
        let max_logical_h = (f64::from(MAX_PATCH_SIDE) / ppp).floor().max(1.0) as u32;
        let logical_w = if logical_view.width <= MAX_PATCH_SIDE {
            let mx = ((max_logical_w.saturating_sub(logical_view.width)) / 2).min(64);
            logical_view.width.saturating_add(2 * mx).min(MAX_PATCH_SIDE)
        } else if logical_view.width.is_multiple_of(2) {
            MAX_PATCH_SIDE
        } else {
            MAX_PATCH_SIDE - 1
        };
        let logical_h = if logical_view.height <= MAX_PATCH_SIDE {
            let my = ((max_logical_h.saturating_sub(logical_view.height)) / 2).min(64);
            logical_view.height.saturating_add(2 * my).min(MAX_PATCH_SIDE)
        } else if logical_view.height.is_multiple_of(2) {
            MAX_PATCH_SIDE
        } else {
            MAX_PATCH_SIDE - 1
        };

        let max_scale = (f64::from(MAX_PATCH_SIDE) / f64::from(logical_w)).min(f64::from(MAX_PATCH_SIDE) / f64::from(logical_h));
        let min_scale = if logical_view.camera.region.depth == 0 { (coordinates::MIN_ROOT_ZOOM / logical_view.camera.zoom).clamp(0.25, 1.0) } else { 0.25 };
        let target_scale = ppp.clamp(min_scale, max_scale);
        let mut pixel_w = ((f64::from(logical_w) * target_scale).round() as u32).clamp(1, MAX_PATCH_SIDE);
        let mut pixel_h = ((f64::from(logical_h) * target_scale).round() as u32).clamp(1, MAX_PATCH_SIDE);
        let raw_scale = (f64::from(pixel_w) / f64::from(logical_w)).min(f64::from(pixel_h) / f64::from(logical_h));
        let cam_center = coordinates::center(&logical_view.camera).map_err(other)?;
        let desired_zoom = logical_view.camera.zoom * raw_scale;
        let (capture_camera, effective_scale) =
            match coordinates::target(logical_view.camera.canvas, cam_center, logical_view.camera.region.depth, desired_zoom) {
                Ok(cam) => (cam, raw_scale),
                Err(_) => {
                    pixel_w = logical_w;
                    pixel_h = logical_h;
                    (logical_view.camera.clone(), 1.0)
                }
            };
        let capture_view = Viewport { camera: capture_camera, width: pixel_w, height: pixel_h };
        Ok(Self { logical_view: logical_view.clone(), capture_view, capture_origin_px: [0, 0], pixel_w, pixel_h, effective_scale })
    }
}

/// Owned live preview snapshot produced off-thread by [`AsyncWorldBlender`] and polled
/// non-blockingly by the UI thread. Cropped tightly around the stroke's dirty region.
#[derive(Clone, Debug)]
pub struct LiveBlendSnapshot {
    pub rev: u64,
    pub layer: u8,
    pub world_rect: WorldRect,
    pub pixel_w: u32,
    pub pixel_h: u32,
    pub premul_rgba: Vec<[f32; 4]>,
    pub mask: Vec<f32>,
    pub total_dirty: Option<WorldRect>,
    pub dirty_stamps: Vec<(WorldRect, u64)>,
}

impl LiveBlendSnapshot {
    pub fn as_live_preview(&self) -> LiveBlendPreview<'_> {
        LiveBlendPreview {
            layer: self.layer,
            world_rect: self.world_rect,
            pixel_w: self.pixel_w,
            pixel_h: self.pixel_h,
            premul_rgba: &self.premul_rgba,
            mask: &self.mask,
        }
    }
}

/// Finished `PatchKind::Blend` payload carrying both encoded PNG blobs (for sync outbox) and
/// pre-decoded RGBA8 / Gray8 frames (so local tile registration skips double PNG decode).
#[derive(Clone, Debug)]
pub struct FinishedBlendPatch {
    pub patch: RasterPatch,
    pub blobs: Vec<(AssetHash, Vec<u8>)>,
    pub rgba_hash: AssetHash,
    pub rgba_frame: Arc<RgbaFrame>,
    pub mask_hash: AssetHash,
    pub mask_frame: Arc<GrayFrame>,
}

/// Interactive Color Smudge / Blender session anchored to a bounded viewport capture.
#[derive(Clone, Debug)]
pub struct WorldBlenderSession {
    layer: u8,
    logical_view: Viewport,
    capture_view: Viewport,
    capture_origin_px: [i32; 2],
    effective_scale: f64,
    capture_rect_world: WorldRect,
    pixel_w: u32,
    pixel_h: u32,
    stroke_opacity: f32,
    lock_alpha: bool,
    live_premul: Vec<[f32; 4]>,
    live_mask: Vec<f32>,
    session: SmudgeSession,
}

impl WorldBlenderSession {
    /// Start a live blender session on `layer` over a captured premultiplied `[f32; 4]` buffer
    /// of dimensions `(pixel_w, pixel_h)` whose pixel `(0, 0)` lies at screen pixel `capture_origin_px`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        layer: u8,
        view: Viewport,
        capture_origin_px: [i32; 2],
        pixel_w: u32,
        pixel_h: u32,
        initial_premul: Vec<[f32; 4]>,
        brush: &BrushSettings,
        smudge: SmudgeSettings,
        fg_color: [f32; 4],
    ) -> Result<Self> {
        Self::new_with_sample_source(layer, view, capture_origin_px, pixel_w, pixel_h, initial_premul, None, brush, smudge, fg_color)
    }

    /// Start a live blender session writing strictly into `target_premul` (`opaque_paper = false`),
    /// while optionally reading carry/blur pickups from an immutable `sample_premul` backdrop
    /// when `smudge.sample_all_layers` is enabled.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_sample_source(
        layer: u8,
        view: Viewport,
        capture_origin_px: [i32; 2],
        pixel_w: u32,
        pixel_h: u32,
        target_premul: Vec<[f32; 4]>,
        sample_premul: Option<Vec<[f32; 4]>>,
        brush: &BrushSettings,
        smudge: SmudgeSettings,
        fg_color: [f32; 4],
    ) -> Result<Self> {
        let capture_view = view.clone();
        Self::build(layer, view, capture_view, capture_origin_px, 1.0, pixel_w, pixel_h, target_premul, sample_premul, brush, smudge, fg_color)
    }

    /// Start a HiDPI-aware blender session from a [`BlenderCaptureSpec`], scaling brush size into
    /// physical capture pixel space and isolating `target_premul` from optional `sample_premul`.
    #[allow(clippy::too_many_arguments)]
    pub fn new_hidpi(
        layer: u8,
        spec: BlenderCaptureSpec,
        target_premul: Vec<[f32; 4]>,
        sample_premul: Option<Vec<[f32; 4]>>,
        brush: &BrushSettings,
        smudge: SmudgeSettings,
        fg_color: [f32; 4],
    ) -> Result<Self> {
        Self::build(
            layer,
            spec.logical_view,
            spec.capture_view,
            spec.capture_origin_px,
            spec.effective_scale,
            spec.pixel_w,
            spec.pixel_h,
            target_premul,
            sample_premul,
            brush,
            smudge,
            fg_color,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        layer: u8,
        logical_view: Viewport,
        capture_view: Viewport,
        capture_origin_px: [i32; 2],
        effective_scale: f64,
        pixel_w: u32,
        pixel_h: u32,
        target_premul: Vec<[f32; 4]>,
        sample_premul: Option<Vec<[f32; 4]>>,
        brush: &BrushSettings,
        smudge: SmudgeSettings,
        fg_color: [f32; 4],
    ) -> Result<Self> {
        if usize::from(layer) >= LAYER_COUNT {
            return Err(error("Layer index must be between 0 and 7"));
        }
        if pixel_w == 0 || pixel_h == 0 || pixel_w > MAX_PATCH_SIDE || pixel_h > MAX_PATCH_SIDE {
            return Err(error("Blender capture dimensions must be between 1 and 2048 pixels"));
        }
        if !effective_scale.is_finite() || effective_scale <= 0.0 {
            return Err(error("Blender effective scale must be positive and finite"));
        }
        let expected = (pixel_w as usize).checked_mul(pixel_h as usize).ok_or_else(|| error("Blender capture pixel count overflow"))?;
        if target_premul.len() != expected {
            return Err(error("Blender initial buffer length does not match dimensions"));
        }
        if let Some(ref sample) = sample_premul
            && sample.len() != expected
        {
            return Err(error("Blender sample source buffer length does not match dimensions"));
        }
        let capture_rect_world = capture_world_rect(&capture_view, capture_origin_px, pixel_w, pixel_h)?;
        let rect = Rect::new(0, 0, pixel_w as i32, pixel_h as i32);
        let target_canvas = SmudgeCanvas::new(rect, target_premul).ok_or_else(|| error("Invalid blender canvas bounds"))?;
        let sample_canvas = match sample_premul {
            Some(buf) => Some(SmudgeCanvas::new(rect, buf).ok_or_else(|| error("Invalid blender sample canvas bounds"))?),
            None => None,
        };
        let mut capture_brush = brush.clone();
        if (effective_scale - 1.0).abs() > 1e-6 {
            let scaled = (brush.size * effective_scale as f32).clamp(0.5, MAX_BRUSH_SIZE);
            capture_brush.resize_with_dual_brush(scaled);
        }
        let stroke_opacity = if capture_brush.opacity.is_finite() { capture_brush.opacity.clamp(0.0, 1.0) } else { 1.0 };
        let zoom = (logical_view.camera.zoom / effective_scale).clamp(0.01, 100.0) as f32;
        let session = SmudgeSession::with_sample_source(target_canvas, sample_canvas, &capture_brush, smudge, fg_color, zoom);
        Ok(Self {
            layer,
            logical_view,
            capture_view,
            capture_origin_px,
            effective_scale,
            capture_rect_world,
            pixel_w,
            pixel_h,
            stroke_opacity,
            lock_alpha: false,
            live_premul: vec![[0.0; 4]; expected],
            live_mask: vec![0.0; expected],
            session,
        })
    }

    /// Configure Lock Transparent Pixels (`preserve_alpha`) for this blender session.
    /// Applies to both the internal [`SmudgeSession`] and the committed `PatchKind::Blend`.
    pub fn with_lock_alpha(mut self, lock_alpha: bool) -> Self {
        self.lock_alpha = lock_alpha;
        self.session.set_lock_alpha(lock_alpha);
        self
    }

    pub fn lock_alpha(&self) -> bool {
        self.lock_alpha
    }

    pub fn layer(&self) -> u8 {
        self.layer
    }

    pub fn capture_rect_world(&self) -> WorldRect {
        self.capture_rect_world
    }

    pub fn pixel_dimensions(&self) -> (u32, u32) {
        (self.pixel_w, self.pixel_h)
    }

    pub fn effective_scale(&self) -> f64 {
        self.effective_scale
    }

    pub fn capture_view(&self) -> &Viewport {
        &self.capture_view
    }

    /// Push logical viewport screen-space pointer samples, mapping into capture pixel space and
    /// returning the dirty world rectangle when pixels changed.
    pub fn push_screen_points(&mut self, points: &[StrokePoint]) -> Option<WorldRect> {
        let cw_half = f64::from(self.capture_view.width) * 0.5;
        let ch_half = f64::from(self.capture_view.height) * 0.5;
        let lw_half = f64::from(self.logical_view.width) * 0.5;
        let lh_half = f64::from(self.logical_view.height) * 0.5;
        let ox = f64::from(self.capture_origin_px[0]);
        let oy = f64::from(self.capture_origin_px[1]);
        let scale = self.effective_scale;
        let local: Vec<StrokePoint> = points
            .iter()
            .filter(|pt| pt.x.is_finite() && pt.y.is_finite())
            .map(|pt| {
                let mut p = *pt;
                p.x = cw_half + (pt.x - lw_half) * scale - ox;
                p.y = ch_half + (pt.y - lh_half) * scale - oy;
                p
            })
            .collect();
        self.push_capture_points(&local)
    }

    /// Push capture-local pointer samples (`(0, 0)` = top-left of capture buffer).
    pub fn push_capture_points(&mut self, points: &[StrokePoint]) -> Option<WorldRect> {
        let dirty = self.session.push_points(points)?;
        self.sync_live_rect(dirty);
        self.local_rect_to_world(dirty)
    }

    /// Union of all world regions modified by this blender session so far.
    pub fn dirty_world_rect(&self) -> Option<WorldRect> {
        self.local_rect_to_world(self.session.dirty_bounds())
    }

    /// Borrow the live tiled blend preview (zero copies, pixel-identical replace-lerp formula).
    pub fn live_preview(&self) -> LiveBlendPreview<'_> {
        LiveBlendPreview {
            layer: self.layer,
            world_rect: self.capture_rect_world,
            pixel_w: self.pixel_w,
            pixel_h: self.pixel_h,
            premul_rgba: &self.live_premul,
            mask: &self.live_mask,
        }
    }

    /// Extract a compact owned [`LiveBlendSnapshot`] cropped around the session's dirty bounds
    /// (with 1 px padding so edge bilinear sampling matches full-buffer filtering).
    pub fn live_preview_snapshot(&self, rev: u64, total_dirty: Option<WorldRect>, dirty_stamps: Vec<(WorldRect, u64)>) -> Option<LiveBlendSnapshot> {
        let dirty = self.session.dirty_bounds();
        let bounds = Rect::new(0, 0, self.pixel_w as i32, self.pixel_h as i32);
        let padded = Rect::new(dirty.x0.saturating_sub(1), dirty.y0.saturating_sub(1), dirty.x1.saturating_add(1), dirty.y1.saturating_add(1));
        let crop = padded.intersect(&bounds);
        if crop.is_empty() {
            return None;
        }
        let world_rect = self.local_rect_to_world(crop)?;
        let cw = crop.width() as usize;
        let ch = crop.height() as usize;
        let count = cw.checked_mul(ch)?;
        let full_w = self.pixel_w as usize;
        let mut premul_rgba = Vec::with_capacity(count);
        let mut mask = Vec::with_capacity(count);
        let x0 = crop.x0 as usize;
        let x1 = crop.x1 as usize;
        for y in crop.y0..crop.y1 {
            let row = y as usize * full_w;
            if let Some(p_slice) = self.live_premul.get(row + x0..row + x1) {
                premul_rgba.extend_from_slice(p_slice);
            }
            if let Some(m_slice) = self.live_mask.get(row + x0..row + x1) {
                mask.extend_from_slice(m_slice);
            }
        }
        if premul_rgba.len() != count || mask.len() != count {
            return None;
        }
        Some(LiveBlendSnapshot {
            rev,
            layer: self.layer,
            world_rect,
            pixel_w: cw as u32,
            pixel_h: ch as u32,
            premul_rgba,
            mask,
            total_dirty: total_dirty.or(Some(world_rect)),
            dirty_stamps,
        })
    }

    /// Finalize the stroke and extract a tightly cropped, validated `PatchKind::Blend` [`RasterPatch`]
    /// plus its two content-addressed PNG blobs (`[(rgba_hash, rgba_png), (mask_hash, mask_png)]`).
    /// Returns `Ok(None)` if no pixels were modified.
    pub fn finish(self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<Option<EncodedPatch>> {
        Ok(self.finish_with_decoded(id, canvas, owner)?.map(|f| (f.patch, f.blobs)))
    }

    /// Finalize the stroke and return BOTH encoded PNG blobs (for sync outbox) AND already-decoded
    /// `RgbaFrame` / `GrayFrame` buffers (to register directly without UI-thread double PNG decode).
    pub fn finish_with_decoded(mut self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<Option<FinishedBlendPatch>> {
        if let Some(dirty) = self.session.finish() {
            self.sync_live_rect(dirty);
        }
        let Some((crop, premul_rgba8, mask_u8)) = self.session.extract_blend_patch() else {
            return Ok(None);
        };
        if crop.is_empty() || crop.x0 < 0 || crop.y0 < 0 || crop.x1 > self.pixel_w as i32 || crop.y1 > self.pixel_h as i32 {
            return Err(error("Extracted blend patch crop is outside capture bounds"));
        }
        let bbox = [crop.x0 as u32, crop.y0 as u32, crop.x1 as u32, crop.y1 as u32];
        let pw = bbox[2] - bbox[0];
        let ph = bbox[3] - bbox[1];
        let (rgba_png, rgba_hash) = encode_rgba8_png(&premul_rgba8, pw, ph)?;
        let (mask_png, mask_hash) = encode_gray8_png(&mask_u8, pw, ph)?;
        let (anchor, offset, width, height) = placement_from_capture_bbox(&self.capture_view, self.capture_origin_px, bbox)?;
        let patch = RasterPatch {
            id,
            canvas,
            owner,
            layer: self.layer,
            anchor,
            offset,
            width,
            height,
            pixel_w: pw,
            pixel_h: ph,
            kind: PatchKind::Blend { asset: rgba_hash, byte_len: rgba_png.len() as u64, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
            preserve_alpha: self.lock_alpha,
        };
        patch.validate().map_err(other)?;
        let rgba_frame = Arc::new(RgbaFrame { width: pw, height: ph, rgba: premul_rgba8 });
        let mask_frame = Arc::new(GrayFrame { width: pw, height: ph, gray: mask_u8 });
        Ok(Some(FinishedBlendPatch { patch, blobs: vec![(rgba_hash, rgba_png), (mask_hash, mask_png)], rgba_hash, rgba_frame, mask_hash, mask_frame }))
    }

    fn sync_live_rect(&mut self, rect: Rect) {
        let bounds = Rect::new(0, 0, self.pixel_w as i32, self.pixel_h as i32);
        let clipped = rect.intersect(&bounds);
        if clipped.is_empty() {
            return;
        }
        let w = self.pixel_w as usize;
        let op = self.stroke_opacity;
        let touched = self.session.touched_mask();
        let patch_accum = self.session.patch_accum();
        for y in clipped.y0..clipped.y1 {
            let row = y as usize * w;
            for x in clipped.x0..clipped.x1 {
                let idx = row + x as usize;
                let raw_m = touched.get(idx).copied().unwrap_or(0.0);
                let m = (raw_m * op).clamp(0.0, 1.0);
                if let Some(slot) = self.live_mask.get_mut(idx) {
                    *slot = m;
                }
                if let Some(slot) = self.live_premul.get_mut(idx) {
                    if m <= 0.0 || raw_m <= 1e-6 {
                        *slot = [0.0; 4];
                    } else {
                        let acc = patch_accum.get(idx).copied().unwrap_or([0.0; 4]);
                        let inv = 1.0 / raw_m;
                        let qa = (acc[3] * inv).clamp(0.0, 1.0);
                        let qr = (acc[0] * inv).clamp(0.0, qa);
                        let qg = (acc[1] * inv).clamp(0.0, qa);
                        let qb = (acc[2] * inv).clamp(0.0, qa);
                        *slot = [qr, qg, qb, qa];
                    }
                }
            }
        }
    }

    fn local_rect_to_world(&self, rect: Rect) -> Option<WorldRect> {
        let bounds = Rect::new(0, 0, self.pixel_w as i32, self.pixel_h as i32);
        let clipped = rect.intersect(&bounds);
        if clipped.is_empty() {
            return None;
        }
        let s0 = [f64::from(self.capture_origin_px[0] + clipped.x0), f64::from(self.capture_origin_px[1] + clipped.y0)];
        let s1 = [f64::from(self.capture_origin_px[0] + clipped.x1), f64::from(self.capture_origin_px[1] + clipped.y1)];
        let p0 = coordinates::screen_to_point(&self.capture_view, s0).ok()?;
        let p1 = coordinates::screen_to_point(&self.capture_view, s1).ok()?;
        Some(WorldRect::new(p0.x.0, p0.y.0, p1.x.0, p1.y.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_paint::{SmudgeMode, SmudgeSettings};

    fn hex(n: u128) -> String {
        format!("{n:032x}")
    }
    fn cid() -> CanvasId {
        CanvasId::new(&hex(1)).unwrap()
    }
    fn owner() -> OwnerId {
        OwnerId::new(&hex(2)).unwrap()
    }
    fn pid(n: u128) -> PatchId {
        PatchId::new(&hex(500 + n)).unwrap()
    }

    #[test]
    fn world_blender_hidpi_capture_scales_zoom_and_size_with_ppp_clamped_to_2048() {
        let view_small = Viewport { camera: coordinates::home(cid()), width: 640, height: 480 };
        let spec_2x = BlenderCaptureSpec::from_viewport(&view_small, 2.0).unwrap();
        assert_eq!(spec_2x.pixel_w, (640 + 128) * 2);
        assert_eq!(spec_2x.pixel_h, (480 + 128) * 2);
        assert!((spec_2x.effective_scale - 2.0).abs() < 1e-6);
        assert!((spec_2x.capture_view.camera.zoom - 2.0).abs() < 1e-6);

        // World FOV of the logical viewport matches 1:1 without widening FOV when mapped back!
        let left_world = coordinates::screen_to_point(&view_small, [0.0, 240.0]).unwrap();
        let right_world = coordinates::screen_to_point(&view_small, [640.0, 240.0]).unwrap();
        let cap_left = coordinates::point_to_screen(&spec_2x.capture_view, left_world).unwrap();
        let cap_right = coordinates::point_to_screen(&spec_2x.capture_view, right_world).unwrap();
        assert!((cap_right[0] - cap_left[0] - 640.0 * 2.0).abs() < 1e-3);

        // Clamping when logical * ppp exceeds MAX_PATCH_SIDE (2048):
        let view_wide = Viewport { camera: coordinates::home(cid()), width: 1400, height: 900 };
        let spec_clamped = BlenderCaptureSpec::from_viewport(&view_wide, 2.0).unwrap();
        assert_eq!(spec_clamped.pixel_w, MAX_PATCH_SIDE);
        assert!(spec_clamped.pixel_h <= MAX_PATCH_SIDE);
        let expected_scale = f64::from(MAX_PATCH_SIDE) / 1400.0;
        assert!((spec_clamped.effective_scale - expected_scale).abs() < 1e-4);
        assert!((spec_clamped.capture_view.camera.zoom - expected_scale).abs() < 1e-4);

        // Verify opaque_paper = false + active-layer isolation on HiDPI session:
        // Layer 1 starts completely transparent [0, 0, 0, 0], while sample_source (all layers with
        // opaque_paper = false) has red paint on the left half and transparent void [0, 0, 0, 0] on the right.
        let view = Viewport { camera: coordinates::home(cid()), width: 64, height: 64 };
        let spec = BlenderCaptureSpec::from_viewport(&view, 2.0).unwrap();
        let n = (spec.pixel_w as usize) * (spec.pixel_h as usize);
        let target_empty = vec![[0.0f32; 4]; n];
        let mut sample_source = vec![[0.0f32; 4]; n];
        for y in 0..spec.pixel_h as usize {
            for x in 0..(spec.pixel_w as usize / 2) {
                sample_source[y * spec.pixel_w as usize + x] = [1.0, 0.0, 0.0, 1.0];
            }
        }
        let mut brush = BrushSettings { size: 14.0, hardness: 0.5, spacing: 0.15, opacity: 1.0, flow: 1.0, ..Default::default() };
        brush.smoothing.enabled = false;
        let smudge = SmudgeSettings {
            mode: SmudgeMode::Dulling,
            smudge_length: 0.85,
            smudge_radius: 0.35,
            color_rate: 0.0,
            blur_strength: None,
            sample_all_layers: true,
        };
        let mut session = WorldBlenderSession::new_hidpi(1, spec.clone(), target_empty, Some(sample_source), &brush, smudge, [0.0; 4]).unwrap();
        let pts: Vec<StrokePoint> = (0..=10).map(|i| StrokePoint::new(24.0 + i as f64 * 2.0, 32.0, 1.0)).collect();
        assert!(session.push_screen_points(&pts).is_some());

        let finished = session.finish_with_decoded(pid(1), cid(), owner()).unwrap().expect("patch produced");
        assert!(finished.patch.pixel_w > 0 && finished.patch.pixel_h > 0);
        // Untouched corner pixels of the extracted patch MUST remain transparent [0, 0, 0, 0], never white paper!
        let m = &finished.mask_frame.gray;
        let r = &finished.rgba_frame.rgba;
        assert!(m.contains(&0), "corner pixels outside round brush stroke must keep mask == 0");
        for (i, &mv) in m.iter().enumerate() {
            if mv == 0 {
                assert_eq!(&r[i * 4..i * 4 + 4], &[0, 0, 0, 0]);
            }
        }
        // Smeared interior must carry red from sample_source onto Layer 1.
        let has_red = m.iter().enumerate().any(|(i, &mv)| mv > 128 && r[i * 4] > 150 && r[i * 4 + 1] < 40);
        assert!(has_red, "sample_all_layers must smear red from sample_source onto empty target layer");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn world_blender_async_worker_completes_stroke_without_ui_double_png_decode() {
        use crate::world_tiles::WorldSceneIndex;
        use crate::world_tiles::compose::decode_patch_asset_png;
        use photocraft_color::BlendMode;
        use photocraft_paint::presets;
        use photocraft_scene::shared::{AcceptedOp, DeviceId, Edit, OpId, PatchAssetRole, WorldOp, WorldState};
        use photocraft_scene::{RegionKey, Srgba, Stroke, StrokeId};

        let canvas = cid();
        let mut world = WorldState::new(canvas, owner(), "AsyncBlender".into()).unwrap();
        let all = presets::builtin();
        let mut b = presets::find(&all, "Hard Round").unwrap().brush.clone();
        b.size = 32.0;
        b.color = [0.9, 0.1, 0.1, 1.0];
        b.opacity = 1.0;
        b.mode = BlendMode::Normal;
        let sb = crate::world_brush::to_stroke_brush(&b, 1.0, false).unwrap();
        let s0 = Stroke {
            id: StrokeId::new(&hex(11)).unwrap(),
            canvas,
            owner: owner(),
            revision: 0,
            layer: 0,
            anchor: RegionKey::default(),
            points: vec![[-10.0, 0.0], [0.0, 0.0]],
            width: 32.0,
            color: Srgba { rgba: [0.9, 0.1, 0.1, 1.0] },
            erase: false,
            brush: Some(Box::new(sb)),
            samples: None,
            preserve_alpha: false,
        };
        let seq = world.next_sequence(DeviceId::new(&hex(101)).unwrap()).unwrap();
        world
            .apply(&AcceptedOp {
                revision: 1,
                op: WorldOp {
                    id: OpId::new(&hex(201)).unwrap(),
                    canvas,
                    author: owner(),
                    device: DeviceId::new(&hex(101)).unwrap(),
                    sequence: seq,
                    authority_epoch: 1,
                    action: Edit::AddStroke { stroke: s0 },
                },
            })
            .unwrap();

        let index = Arc::new(WorldSceneIndex::new(&world).unwrap());
        let view = Viewport { camera: coordinates::home(canvas), width: 128, height: 128 };
        let mut brush = BrushSettings { size: 20.0, hardness: 0.5, spacing: 0.15, opacity: 1.0, flow: 1.0, ..Default::default() };
        brush.smoothing.enabled = false;
        let smudge =
            SmudgeSettings { mode: SmudgeMode::Dulling, smudge_length: 0.8, smudge_radius: 0.4, color_rate: 0.0, blur_strength: None, sample_all_layers: true };
        let worker = AsyncWorldBlender::start(AsyncBlenderRequest {
            index,
            view,
            pixels_per_point: 2.0,
            layer: 1,
            hidden_layers: 0,
            elapsed_ms: 0,
            brush,
            smudge,
            fg_color: [0.0; 4],
            resolve_asset: Arc::new(|_| Err(error("no media"))),
        })
        .unwrap();

        let pts: Vec<StrokePoint> = (0..=8).map(|i| StrokePoint::new(56.0 + i as f64 * 2.5, 64.0, 1.0)).collect();
        assert!(worker.push_screen_points(&pts));

        // Poll non-blockingly for live preview snapshot from worker thread.
        let mut got_preview = None;
        for _ in 0..200 {
            if let Some(snap) = worker.poll_latest_preview() {
                got_preview = Some(snap);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let snap = got_preview.expect("async worker must publish live preview snapshot");
        assert_eq!(snap.layer, 1);
        assert!(snap.pixel_w > 0 && snap.pixel_h > 0);
        assert!(snap.mask.iter().any(|&m| m > 0.5));

        let finished = worker.finish(pid(2), canvas, owner()).unwrap().expect("async finish must return patch");
        assert_eq!(finished.blobs.len(), 2);
        assert_eq!(finished.rgba_frame.width, finished.patch.pixel_w);
        assert_eq!(finished.rgba_frame.height, finished.patch.pixel_h);
        assert_eq!(finished.mask_frame.width, finished.patch.pixel_w);
        assert_eq!(finished.mask_frame.height, finished.patch.pixel_h);

        // Pre-decoded buffers must match PNG blobs bit-for-bit (eliminating UI double PNG decode).
        let rgba_png = &finished.blobs.iter().find(|(h, _)| *h == finished.rgba_hash).unwrap().1;
        let mask_png = &finished.blobs.iter().find(|(h, _)| *h == finished.mask_hash).unwrap().1;
        let crate::world_tiles::DecodedPatchAsset::Rgba(decoded_rgba) =
            decode_patch_asset_png(rgba_png, finished.patch.pixel_w, finished.patch.pixel_h, PatchAssetRole::Rgba8).unwrap()
        else {
            panic!("expected rgba");
        };
        let crate::world_tiles::DecodedPatchAsset::Gray(decoded_mask) =
            decode_patch_asset_png(mask_png, finished.patch.pixel_w, finished.patch.pixel_h, PatchAssetRole::Gray8).unwrap()
        else {
            panic!("expected gray");
        };
        assert_eq!(finished.rgba_frame.rgba, decoded_rgba.rgba);
        assert_eq!(finished.mask_frame.gray, decoded_mask.gray);

        // Layer 1 patch must preserve transparent untouched pixels and smear red from Layer 0!
        let has_red = finished
            .mask_frame
            .gray
            .iter()
            .enumerate()
            .any(|(i, &mv)| mv > 128 && finished.rgba_frame.rgba[i * 4] > 150 && finished.rgba_frame.rgba[i * 4 + 2] < 40);
        assert!(has_red, "async sample_all_layers must smear Layer 0 red onto Layer 1");
    }
}
