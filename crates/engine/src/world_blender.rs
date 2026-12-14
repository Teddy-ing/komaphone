//! Live streaming Color Smudge / Blender session wrapper for shared canvases (WASM-safe).
//!
//! Wraps [`photocraft_paint::SmudgeSession`] over a bounded viewport capture, incrementally
//! derives a zero-seam [`LiveBlendPreview`] for tiled rendering on every pointer move, and
//! extracts a tightly cropped, validated `PatchKind::Blend` [`RasterPatch`] + PNG blobs on finish.
use photocraft_geom::Rect;
use photocraft_paint::{BrushSettings, SmudgeCanvas, SmudgeSession, SmudgeSettings, StrokePoint};
use photocraft_scene::shared::patch::{MAX_PATCH_SIDE, PatchKind, RasterPatch};
use photocraft_scene::shared::{LAYER_COUNT, PatchId};
use photocraft_scene::spatial::WorldRect;
use photocraft_scene::{CanvasId, OwnerId, Viewport, coordinates};

use crate::world_flood_fill::{EncodedPatch, capture_world_rect, encode_gray8_png, encode_rgba8_png, placement_from_capture_bbox};
use crate::world_tiles::LiveBlendPreview;
use crate::{EngineError, Result};

fn error(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}
fn other(message: impl std::fmt::Display) -> EngineError {
    error(message.to_string())
}

/// Interactive Color Smudge / Blender session anchored to a bounded viewport capture.
#[derive(Clone, Debug)]
pub struct WorldBlenderSession {
    layer: u8,
    view: Viewport,
    capture_origin_px: [i32; 2],
    capture_rect_world: WorldRect,
    pixel_w: u32,
    pixel_h: u32,
    stroke_opacity: f32,
    orig: Vec<[f32; 4]>,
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
        if usize::from(layer) >= LAYER_COUNT {
            return Err(error("Layer index must be between 0 and 7"));
        }
        if pixel_w == 0 || pixel_h == 0 || pixel_w > MAX_PATCH_SIDE || pixel_h > MAX_PATCH_SIDE {
            return Err(error("Blender capture dimensions must be between 1 and 2048 pixels"));
        }
        let expected = (pixel_w as usize).checked_mul(pixel_h as usize).ok_or_else(|| error("Blender capture pixel count overflow"))?;
        if initial_premul.len() != expected {
            return Err(error("Blender initial buffer length does not match dimensions"));
        }
        let capture_rect_world = capture_world_rect(&view, capture_origin_px, pixel_w, pixel_h)?;
        let rect = Rect::new(0, 0, pixel_w as i32, pixel_h as i32);
        let orig = initial_premul.clone();
        let canvas = SmudgeCanvas::new(rect, initial_premul).ok_or_else(|| error("Invalid blender canvas bounds"))?;
        let stroke_opacity = if brush.opacity.is_finite() { brush.opacity.clamp(0.0, 1.0) } else { 1.0 };
        let zoom = view.camera.zoom.clamp(0.01, 100.0) as f32;
        let session = SmudgeSession::with_zoom(canvas, brush, smudge, fg_color, zoom);
        Ok(Self {
            layer,
            view,
            capture_origin_px,
            capture_rect_world,
            pixel_w,
            pixel_h,
            stroke_opacity,
            orig,
            live_premul: vec![[0.0; 4]; expected],
            live_mask: vec![0.0; expected],
            session,
        })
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

    /// Push viewport screen-space pointer samples, returning the dirty world rectangle when pixels changed.
    pub fn push_screen_points(&mut self, points: &[StrokePoint]) -> Option<WorldRect> {
        let ox = f64::from(self.capture_origin_px[0]);
        let oy = f64::from(self.capture_origin_px[1]);
        let local: Vec<StrokePoint> = points
            .iter()
            .map(|pt| {
                let mut p = *pt;
                p.x -= ox;
                p.y -= oy;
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

    /// Finalize the stroke and extract a tightly cropped, validated `PatchKind::Blend` [`RasterPatch`]
    /// plus its two content-addressed PNG blobs (`[(rgba_hash, rgba_png), (mask_hash, mask_png)]`).
    /// Returns `Ok(None)` if no pixels were modified.
    pub fn finish(mut self, id: PatchId, canvas: CanvasId, owner: OwnerId) -> Result<Option<EncodedPatch>> {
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
        let (anchor, offset, width, height) = placement_from_capture_bbox(&self.view, self.capture_origin_px, bbox)?;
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
        };
        patch.validate().map_err(other)?;
        Ok(Some((patch, vec![(rgba_hash, rgba_png), (mask_hash, mask_png)])))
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
        let pixels = self.session.canvas().pixels();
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
                    if m <= 1e-5 {
                        *slot = [0.0; 4];
                    } else {
                        let cur = pixels.get(idx).copied().unwrap_or([0.0; 4]);
                        let orig = self.orig.get(idx).copied().unwrap_or([0.0; 4]);
                        let inv_m = 1.0 / m;
                        let keep = 1.0 - m;
                        let qa = ((cur[3] - orig[3] * keep) * inv_m).clamp(0.0, 1.0);
                        let qr = ((cur[0] - orig[0] * keep) * inv_m).clamp(0.0, qa);
                        let qg = ((cur[1] - orig[1] * keep) * inv_m).clamp(0.0, qa);
                        let qb = ((cur[2] - orig[2] * keep) * inv_m).clamp(0.0, qa);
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
        let p0 = coordinates::screen_to_point(&self.view, s0).ok()?;
        let p1 = coordinates::screen_to_point(&self.view, s1).ok()?;
        Some(WorldRect::new(p0.x.0, p0.y.0, p1.x.0, p1.y.0))
    }
}
