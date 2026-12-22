//! Shared Canvas straight-line tool options, transient drag state, vector mask rasterization
//! (reusing `photocraft_vector` for exact parity with PhotoCraft's Line tool), and live preview.
//!
//! Plain solid round-capped lines without arrowheads commit as 2-point `Edit::AddStroke` records
//! (`brush: None` when opaque, or a clean round `StrokeBrush` when `opacity < 1.0` since legacy
//! strokes require `alpha == 1.0`) so they remain infinitely sharp across all deep-zoom levels.
//! Lines using flat/square caps, dashed/dotted patterns, or arrowheads commit atomically as a
//! single `PatchKind::Fill` `RasterPatch` with an anti-aliased `Gray8` coverage mask rendered by
//! `photocraft_vector::CompiledShape` and composited once at the requested opacity (zero wire or
//! schema version bumps).

use egui::{
    Area, Color32, ColorImage, Context, Frame, Id, Label, Margin, Modifiers, Order, Painter, Pos2, Rect, RichText, Stroke, TextureHandle, TextureOptions, Ui,
    pos2, vec2,
};
use photocraft_doc::{Color, Fill, LineCap, Path, ShapeLayer, ShapeStroke, Subpath};
use photocraft_engine::scene::{
    self, CanvasId, RegionKey, Srgba, StrokeId, Viewport, Wide, coordinates,
    shared::{PatchId, PatchKind, RasterPatch},
};
use photocraft_engine::world_flood_fill::encode_gray8_png;
use photocraft_geom::{Rect as GeomRect, Size as GeomSize};
use photocraft_paint::MAX_BRUSH_SIZE;
use photocraft_vector::CompiledShape;
use serde::{Deserialize, Serialize};

use super::PhotocraftApp;
use crate::theme::Tokens;

pub(crate) const DEFAULT_LINE_WEIGHT: f32 = 3.0;
pub(crate) const DEFAULT_LINE_OPACITY: f32 = 1.0;
pub(crate) const DEFAULT_ARROW_WIDTH: f32 = 24.0;
pub(crate) const DEFAULT_ARROW_LENGTH: f32 = 26.0;
pub(crate) const DEFAULT_ARROW_CONCAVITY: f32 = 0.0;
pub(crate) const MAX_ARROW_SIZE: f32 = 4096.0;

const MIN_LINE_LENGTH_PX: f64 = 1.0;
const PATCH_PADDING_PX: f64 = 2.0;
const MAX_PREVIEW_SIDE: f64 = 1024.0;
const MAX_PATCH_LOCAL_SIZE: f64 = 8192.0;
const PREVIEW_CACHE_ID: &str = "world-line-drag-render";
#[cfg(not(target_arch = "wasm32"))]
const GPU_OVERLAY_CACHE_ID: &str = "world-line-drag-gpu-overlay";
const READOUT_AREA_ID: &str = "world-line-drag-readout";

/// Stroke pattern for the Shared Canvas Line tool (matches PhotoCraft `StrokeOptions` presets).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldLineStyle {
    #[default]
    Solid,
    Dashed,
    Dotted,
}

impl WorldLineStyle {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Solid => "Solid",
            Self::Dashed => "Dashed",
            Self::Dotted => "Dotted",
        }
    }
}

/// Endpoint cap style for the Shared Canvas Line tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldLineCap {
    #[default]
    Round,
    Flat,
    Square,
}

impl WorldLineCap {
    pub(crate) fn to_doc(self) -> LineCap {
        match self {
            Self::Round => LineCap::Round,
            Self::Flat => LineCap::Butt,
            Self::Square => LineCap::Square,
        }
    }
}

/// Persisted-friendly options for the Shared Canvas Line tool.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldLineOptions {
    pub weight: f32,
    pub opacity: f32,
    pub style: WorldLineStyle,
    pub cap: WorldLineCap,
    pub arrow_start: bool,
    pub arrow_end: bool,
    pub arrow_width: f32,
    pub arrow_length: f32,
    pub arrow_concavity: f32,
}

impl Default for WorldLineOptions {
    fn default() -> Self {
        Self {
            weight: DEFAULT_LINE_WEIGHT,
            opacity: DEFAULT_LINE_OPACITY,
            style: WorldLineStyle::Solid,
            cap: WorldLineCap::Round,
            arrow_start: false,
            arrow_end: false,
            arrow_width: DEFAULT_ARROW_WIDTH,
            arrow_length: DEFAULT_ARROW_LENGTH,
            arrow_concavity: DEFAULT_ARROW_CONCAVITY,
        }
    }
}

impl WorldLineOptions {
    /// Clamp numeric values into valid finite ranges (defends against hand-edited persisted JSON).
    pub(crate) fn sanitize(&mut self) {
        self.weight = clamp_finite(self.weight, 1.0, MAX_BRUSH_SIZE, DEFAULT_LINE_WEIGHT);
        self.opacity = clamp_finite(self.opacity, 0.0, 1.0, DEFAULT_LINE_OPACITY);
        self.arrow_width = clamp_finite(self.arrow_width, 1.0, MAX_ARROW_SIZE, DEFAULT_ARROW_WIDTH);
        self.arrow_length = clamp_finite(self.arrow_length, 1.0, MAX_ARROW_SIZE, DEFAULT_ARROW_LENGTH);
        self.arrow_concavity = clamp_finite(self.arrow_concavity, 0.0, 100.0, DEFAULT_ARROW_CONCAVITY);
    }

    pub(crate) fn has_arrows(self) -> bool {
        self.arrow_start || self.arrow_end
    }

    /// True when this line is represented losslessly as a 2-point `Edit::AddStroke` (`brush: None`).
    pub(crate) fn uses_stroke(self) -> bool {
        self.style == WorldLineStyle::Solid && self.cap == WorldLineCap::Round && !self.has_arrows()
    }

    pub(crate) fn arrows_label(self) -> &'static str {
        match (self.arrow_start, self.arrow_end) {
            (false, false) => "Arrows",
            (true, false) => "\u{2190} Arrow",
            (false, true) => "Arrow \u{2192}",
            (true, true) => "\u{2190} \u{2192}",
        }
    }

    fn effective_cap(self) -> LineCap {
        if self.style == WorldLineStyle::Dotted { LineCap::Round } else { self.cap.to_doc() }
    }

    fn cache_bits(self) -> [u32; 7] {
        let style_bits = match self.style {
            WorldLineStyle::Solid => 0,
            WorldLineStyle::Dashed => 1,
            WorldLineStyle::Dotted => 2,
        };
        let cap_bits = match self.cap {
            WorldLineCap::Round => 0,
            WorldLineCap::Flat => 1,
            WorldLineCap::Square => 2,
        };
        let flags = u32::from(self.arrow_start) | (u32::from(self.arrow_end) << 1);
        [
            self.weight.to_bits(),
            self.opacity.to_bits(),
            style_bits | (cap_bits << 4) | (flags << 8),
            self.arrow_width.to_bits(),
            self.arrow_length.to_bits(),
            self.arrow_concavity.to_bits(),
            0,
        ]
    }
}

fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() { value.clamp(min, max) } else { fallback }
}

/// `[` / `]` step matching PhotoCraft's `brush_key_cmds::size_step`: 25% step, at least 1 px.
pub(crate) fn step_line_weight(size: f32, up: bool) -> f32 {
    let base = clamp_finite(size, 1.0, MAX_BRUSH_SIZE, DEFAULT_LINE_WEIGHT);
    let next = if up { (base * 1.25).round().max(base + 1.0) } else { (base / 1.25).round().min(base - 1.0) };
    next.clamp(1.0, MAX_BRUSH_SIZE)
}

/// Snap `end` to the nearest 45-degree ray from `start`, preserving segment length
/// (matches PhotoCraft's `vector_ui::shapes::shape_geometry` for `Tool::Line`).
pub(crate) fn snap_line_end_45(start: [f64; 2], end: [f64; 2]) -> [f64; 2] {
    let dx = end[0] - start[0];
    let dy = end[1] - start[1];
    if !dx.is_finite() || !dy.is_finite() {
        return start;
    }
    let len = dx.hypot(dy);
    if len <= 0.0 || !len.is_finite() {
        return start;
    }
    let angle = (dy.atan2(dx) / std::f64::consts::FRAC_PI_4).round() * std::f64::consts::FRAC_PI_4;
    [start[0] + len * angle.cos(), start[1] + len * angle.sin()]
}

/// Transient rubber-band drag state for an in-progress Shared Canvas straight line.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LineDraft {
    pub account: photocraft_engine::worlds::Account,
    pub canvas: CanvasId,
    pub id: StrokeId,
    pub layer: u8,
    pub preserve_alpha: bool,
    pub viewport: Viewport,
    pub anchor: RegionKey,
    /// Endpoints in logical points relative to the `world.drawing` viewport origin.
    pub start_screen: [f64; 2],
    pub end_screen: [f64; 2],
    pub last_pointer_screen: [f64; 2],
    pub modifiers: Modifiers,
    /// `Space` held mid-drag repositions both endpoints together without panning the canvas.
    pub reposition: bool,
    /// Line thickness in `viewport.camera.region.depth` local units.
    pub width_local: f64,
    /// Line thickness in logical screen points at drag start.
    pub screen_width: f64,
    /// Arrowhead scale factor (`1.0` for screen width; zoom ratio when canvas-width-locked).
    pub arrow_scale: f64,
    /// Line RGBA (`rgba[3]` carries `options.opacity`).
    pub color: Srgba,
    pub options: WorldLineOptions,
}

impl LineDraft {
    /// Update the active rubber-band drag to a new viewport-local logical pointer position.
    pub(crate) fn move_pointer(&mut self, screen: [f64; 2]) {
        if !screen[0].is_finite() || !screen[1].is_finite() {
            return;
        }
        if self.reposition {
            let dx = screen[0] - self.last_pointer_screen[0];
            let dy = screen[1] - self.last_pointer_screen[1];
            self.start_screen[0] += dx;
            self.start_screen[1] += dy;
            self.end_screen[0] += dx;
            self.end_screen[1] += dy;
        } else {
            self.end_screen = screen;
        }
        self.last_pointer_screen = screen;
    }

    /// Endpoint after applying `Shift` 45-degree angle snapping.
    pub(crate) fn effective_end_screen(&self) -> [f64; 2] {
        if self.modifiers.shift { snap_line_end_45(self.start_screen, self.end_screen) } else { self.end_screen }
    }

    /// Segment length in logical points and angle in degrees (`-180..=180`, 0 = right, + = up).
    pub(crate) fn length_and_angle_deg(&self) -> (f64, f64) {
        let end = self.effective_end_screen();
        let dx = end[0] - self.start_screen[0];
        let dy = end[1] - self.start_screen[1];
        if !dx.is_finite() || !dy.is_finite() {
            return (0.0, 0.0);
        }
        let len = dx.hypot(dy);
        if len <= 0.0 || !len.is_finite() {
            return (0.0, 0.0);
        }
        let deg = (-dy).atan2(dx).to_degrees();
        let normalized = if deg.abs() < 0.05 {
            0.0
        } else if (deg + 180.0).abs() < 0.05 {
            180.0
        } else {
            deg
        };
        (len, normalized)
    }

    pub(crate) fn is_long_enough(&self) -> bool {
        let end = self.effective_end_screen();
        let dx = end[0] - self.start_screen[0];
        let dy = end[1] - self.start_screen[1];
        dx.is_finite() && dy.is_finite() && dx.hypot(dy) >= MIN_LINE_LENGTH_PX
    }
}

/// Shortened shaft endpoints for dashed/dotted arrow lines, matching the exact notch formula
/// in `photocraft_vector::shapes::arrow_line`.
fn arrow_shaft_endpoints(a: (f64, f64), b: (f64, f64), start: bool, end: bool, length: f64, concavity: f64) -> Option<((f64, f64), (f64, f64))> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let distance = dx.hypot(dy);
    if !distance.is_finite() || distance < MIN_LINE_LENGTH_PX {
        return None;
    }
    let (ux, uy) = (dx / distance, dy / distance);
    let size = (if length.is_finite() { length.max(1.0) } else { 1.0 }).min(distance * if start && end { 0.49 } else { 0.9 });
    let requested_notch = concavity.clamp(0.0, 100.0) / 100.0;
    let max_notch = 0.75;
    let notch = if requested_notch <= 0.5 { requested_notch } else { 0.5 + (requested_notch - 0.5) * (max_notch - 0.5) / 0.5 };
    let inner = size * (1.0 - notch);
    let sa = if start { (a.0 + ux * inner, a.1 + uy * inner) } else { a };
    let sb = if end { (b.0 - ux * inner, b.1 - uy * inner) } else { b };
    if (sb.0 - sa.0).hypot(sb.1 - sa.1) > 1e-4 { Some((sa, sb)) } else { None }
}

fn white_fill() -> Fill {
    Fill::Solid(Color::rgba(1.0, 1.0, 1.0, 1.0))
}

/// Build the one or two `ShapeLayer`s (rendered at full mask alpha) representing the line.
/// Returning separate shaft/head layers lets dashed/dotted arrow lines avoid double-alpha seams
/// when composited together via per-pixel `max` into a single `Gray8` coverage mask.
fn build_line_mask_shapes(
    a: (f64, f64),
    b: (f64, f64),
    weight: f64,
    arrow_scale: f64,
    mut options: WorldLineOptions,
) -> (Option<ShapeLayer>, Option<ShapeLayer>) {
    options.sanitize();
    let w = if weight.is_finite() && weight > 0.0 { weight } else { return (None, None) };
    let asc = if arrow_scale.is_finite() && arrow_scale > 0.0 { arrow_scale } else { 1.0 };
    let aw = f64::from(options.arrow_width) * asc;
    let al = f64::from(options.arrow_length) * asc;
    let conc = f64::from(options.arrow_concavity);
    let has_arrows = options.has_arrows();

    let make_stroke = |path: Path, dashes: Vec<f32>, cap: LineCap| ShapeLayer {
        path,
        fill: None,
        stroke: Some(ShapeStroke { width: w as f32, paint: white_fill(), cap, dashes, opacity: 1.0, ..Default::default() }),
        ..Default::default()
    };

    if options.style == WorldLineStyle::Solid {
        if !has_arrows {
            let layer = if options.cap == WorldLineCap::Flat {
                ShapeLayer { path: photocraft_vector::shapes::line(a, b, w), fill: Some(white_fill()), stroke: None, ..Default::default() }
            } else {
                make_stroke(Path::new(vec![Subpath::polyline(&[a, b])]), Vec::new(), options.effective_cap())
            };
            return (Some(layer), None);
        }
        let path = photocraft_vector::shapes::arrow_line(a, b, w, options.arrow_start, options.arrow_end, aw, al, conc);
        if path.subpaths.is_empty() {
            return (None, None);
        }
        let body = ShapeLayer { path, fill: Some(white_fill()), stroke: None, ..Default::default() };
        // Give any free (non-arrow) endpoint a clean round cap when Round is selected, keeping
        // arrow notches exact from `arrow_line`.
        let free_cap = if options.cap == WorldLineCap::Round {
            let r = w * 0.5;
            let mut caps = Vec::new();
            if !options.arrow_start {
                caps.extend(photocraft_vector::shapes::ellipse(a.0 - r, a.1 - r, w, w).subpaths);
            }
            if !options.arrow_end {
                caps.extend(photocraft_vector::shapes::ellipse(b.0 - r, b.1 - r, w, w).subpaths);
            }
            (!caps.is_empty()).then(|| ShapeLayer { path: Path::new(caps), fill: Some(white_fill()), stroke: None, ..Default::default() })
        } else {
            None
        };
        return (Some(body), free_cap);
    }

    let dashes = match options.style {
        WorldLineStyle::Solid => Vec::new(),
        WorldLineStyle::Dashed => vec![4.0, 2.0],
        WorldLineStyle::Dotted => vec![0.0, 2.0],
    };
    let cap = options.effective_cap();
    if !has_arrows {
        return (Some(make_stroke(Path::new(vec![Subpath::polyline(&[a, b])]), dashes, cap)), None);
    }

    let arrow_path = photocraft_vector::shapes::arrow_line(a, b, w, options.arrow_start, options.arrow_end, aw, al, conc);
    let heads_subpaths: Vec<Subpath> = arrow_path.subpaths.into_iter().skip(1).collect();
    let heads =
        (!heads_subpaths.is_empty()).then(|| ShapeLayer { path: Path::new(heads_subpaths), fill: Some(white_fill()), stroke: None, ..Default::default() });
    let shaft = arrow_shaft_endpoints(a, b, options.arrow_start, options.arrow_end, al, conc)
        .map(|(sa, sb)| make_stroke(Path::new(vec![Subpath::polyline(&[sa, sb])]), dashes, cap));
    (shaft, heads)
}

/// Rasterize the line into a tightly bounded `Gray8` coverage mask inside `canvas`.
/// Returns `(pixel_bounds, gray8_bytes)` in row-major order.
pub(crate) fn rasterize_line_mask(
    a: (f64, f64),
    b: (f64, f64),
    weight: f64,
    arrow_scale: f64,
    options: WorldLineOptions,
    canvas: GeomRect,
) -> Option<(GeomRect, Vec<u8>)> {
    if canvas.is_empty() {
        return None;
    }
    let (primary, secondary) = build_line_mask_shapes(a, b, weight, arrow_scale, options);
    let mut compiled = Vec::new();
    let mut union_bounds: Option<GeomRect> = None;
    for shape in [primary, secondary].into_iter().flatten() {
        let cs = CompiledShape::new(&shape, photocraft_vector::DEFAULT_TOLERANCE, canvas);
        if let Some(sb) = cs.bounds() {
            let clipped = sb.intersect(&canvas);
            if !clipped.is_empty() {
                union_bounds = Some(match union_bounds {
                    Some(prev) => prev.union(&clipped),
                    None => clipped,
                });
                compiled.push((cs, clipped));
            }
        }
    }
    let bounds = union_bounds?;
    if bounds.is_empty() {
        return None;
    }
    let bw = bounds.width() as usize;
    let bh = bounds.height() as usize;
    let total = bw.checked_mul(bh)?;
    let mut mask = vec![0u8; total];
    let mut any_nonzero = false;
    for (cs, _) in compiled {
        let rgba = cs.render_rgba(bounds);
        for (dst, px) in mask.iter_mut().zip(&rgba) {
            let a_u8 = (px[3].clamp(0.0, 1.0) * 255.0).round() as u8;
            if a_u8 > *dst {
                *dst = a_u8;
                any_nonzero = true;
            }
        }
    }
    any_nonzero.then_some((bounds, mask))
}

/// Conservative viewport-local bounding box `[min_x, min_y, max_x, max_y]` covering the line and arrowheads.
fn conservative_bounds(start: [f64; 2], end: [f64; 2], weight: f64, arrow_scale: f64, options: WorldLineOptions) -> Option<[f64; 4]> {
    if !start[0].is_finite() || !start[1].is_finite() || !end[0].is_finite() || !end[1].is_finite() || !weight.is_finite() || weight <= 0.0 {
        return None;
    }
    // Diagonal factor covers square caps (`sqrt(2)/2`) plus generous arrowhead half-extent.
    let mut margin = weight * 0.75 + PATCH_PADDING_PX;
    if options.has_arrows() {
        let head_reach = f64::from(options.arrow_width.max(options.arrow_length)) * arrow_scale.max(0.0) * 0.6;
        margin = margin.max(head_reach + PATCH_PADDING_PX);
    }
    if !margin.is_finite() {
        return None;
    }
    Some([start[0].min(end[0]) - margin, start[1].min(end[1]) - margin, start[0].max(end[0]) + margin, start[1].max(end[1]) + margin])
}

pub(crate) type LinePatchAsset = (scene::shared::media::AssetHash, Vec<u8>);
pub(crate) type LinePatchOutput = (RasterPatch, Vec<LinePatchAsset>);

/// Build a validated `PatchKind::Fill` [`RasterPatch`] and its Gray8 PNG blob
/// for a completed vector line (dashed, dotted, flat/square cap, or arrowheads).
pub(crate) fn build_line_patch(draft: &LineDraft, patch_id: PatchId, pixels_per_point: f32) -> Result<LinePatchOutput, String> {
    let start = draft.start_screen;
    let end = draft.effective_end_screen();
    if !draft.is_long_enough() {
        return Err("Line is too short".into());
    }
    let Some([min_x, min_y, max_x, max_y]) = conservative_bounds(start, end, draft.screen_width, draft.arrow_scale, draft.options) else {
        return Err("Line coordinates are invalid".into());
    };
    let bx0 = min_x.floor();
    let by0 = min_y.floor();
    let raw_w = (max_x.ceil() - bx0).max(1.0);
    let raw_h = (max_y.ceil() - by0).max(1.0);
    if !raw_w.is_finite() || !raw_h.is_finite() {
        return Err("Line bounds overflow".into());
    }
    let max_side_f = f64::from(scene::shared::patch::MAX_PATCH_SIDE);
    let dpi = f64::from(clamp_finite(pixels_per_point, 1.0, 2.0, 1.0));
    let desired_scale = if raw_w * raw_h <= 512.0 * 512.0 { dpi.max(2.0) } else { dpi };
    let scale = (max_side_f / raw_w.max(raw_h)).min(desired_scale);
    if !scale.is_finite() || scale <= 0.0 {
        return Err("Line scale is invalid".into());
    }
    let canvas_w = (raw_w * scale).ceil().clamp(1.0, max_side_f) as u32;
    let canvas_h = (raw_h * scale).ceil().clamp(1.0, max_side_f) as u32;
    let canvas = GeomRect::from_size(GeomSize::new(canvas_w, canvas_h));

    let a_px = ((start[0] - bx0) * scale, (start[1] - by0) * scale);
    let b_px = ((end[0] - bx0) * scale, (end[1] - by0) * scale);
    let Some((tight, mask)) = rasterize_line_mask(a_px, b_px, draft.screen_width * scale, draft.arrow_scale * scale, draft.options, canvas) else {
        return Err("Line produced no visible pixels".into());
    };

    // Add a 1-px transparent border where space remains so bilinear upsampling never bleeds.
    let pad = 1i32;
    let px0 = tight.x0.saturating_sub(pad).max(0);
    let py0 = tight.y0.saturating_sub(pad).max(0);
    let px1 = tight.x1.saturating_add(pad).min(canvas_w as i32);
    let py1 = tight.y1.saturating_add(pad).min(canvas_h as i32);
    let out_w = (px1 - px0).max(1) as u32;
    let out_h = (py1 - py0).max(1) as u32;
    let mut padded = vec![0u8; (out_w as usize).saturating_mul(out_h as usize)];
    let tw = tight.width() as usize;
    let ow = out_w as usize;
    let dx = (tight.x0 - px0) as usize;
    let dy = (tight.y0 - py0) as usize;
    for row in 0..tight.height() as usize {
        let src_start = row * tw;
        let dst_start = (row + dy) * ow + dx;
        if let (Some(src), Some(dst)) = (mask.get(src_start..src_start + tw), padded.get_mut(dst_start..dst_start + tw)) {
            dst.copy_from_slice(src);
        }
    }

    let world_s0 = [bx0 + f64::from(px0) / scale, by0 + f64::from(py0) / scale];
    let world_s1 = [bx0 + f64::from(px1) / scale, by0 + f64::from(py1) / scale];
    let p0 = coordinates::screen_to_point(&draft.viewport, world_s0).map_err(|e| e.to_string())?;
    let p1 = coordinates::screen_to_point(&draft.viewport, world_s1).map_err(|e| e.to_string())?;
    let depth = draft.viewport.camera.region.depth;
    let span = coordinates::region_span(depth).map_err(|e| e.to_string())?;
    let unit = coordinates::local_unit(depth).map_err(|e| e.to_string())? as f64;
    let anchor = RegionKey { depth, x: Wide(p0.x.0.div_euclid(span)), y: Wide(p0.y.0.div_euclid(span)) };
    let offset = coordinates::local_at(&anchor, p0).map_err(|e| e.to_string())?;
    let width = (p1.x.0 - p0.x.0) as f64 / unit;
    let height = (p1.y.0 - p0.y.0) as f64 / unit;
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 || width > MAX_PATCH_LOCAL_SIZE || height > MAX_PATCH_LOCAL_SIZE {
        return Err("This line exceeds the canvas patch limit at this scale. Draw a shorter line or zoom in.".into());
    }

    let (mask_png, mask_hash) = encode_gray8_png(&padded, out_w, out_h).map_err(|e| e.to_string())?;
    let patch = RasterPatch {
        id: patch_id,
        canvas: draft.canvas,
        owner: draft.account.profile,
        layer: draft.layer,
        anchor,
        offset,
        width,
        height,
        pixel_w: out_w,
        pixel_h: out_h,
        kind: PatchKind::Fill { color: draft.color, mask_asset: mask_hash, mask_byte_len: mask_png.len() as u64 },
        preserve_alpha: draft.preserve_alpha,
    };
    patch.validate().map_err(|e| e.to_string())?;
    Ok((patch, vec![(mask_hash, mask_png)]))
}

#[derive(Clone, PartialEq, Eq)]
struct PreviewKey {
    a: [u64; 2],
    b: [u64; 2],
    weight: u64,
    arrow_scale: u64,
    clip: [u32; 4],
    color: [u32; 4],
    options: [u32; 7],
}

#[derive(Clone)]
struct PreviewCache {
    key: PreviewKey,
    image_rect: Rect,
    texture: TextureHandle,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, PartialEq, Eq)]
struct GpuOverlayKey {
    a: [u64; 2],
    b: [u64; 2],
    weight: u64,
    arrow_scale: u64,
    view: [u32; 2],
    surface: [u32; 2],
    color: [u32; 4],
    options: [u32; 7],
    layer: u8,
    preserve_alpha: bool,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct GpuOverlayCache {
    key: GpuOverlayKey,
    overlay: crate::komaphone_world_gpu::OwnedLayerOverlay,
}

/// Rasterize an active `LineDraft` into a premultiplied RGBA8 buffer positioned in physical
/// canvas surface pixels so `WorldGpu` / `CpuTilePresenter` composite it at `draft.layer`'s
/// exact z-index with live blend mode, layer opacity, and `preserve_alpha` / `lock_alpha`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn raster_overlay_for_gpu(
    draft: &LineDraft,
    ctx: &Context,
    view: &Viewport,
    surface_size: [u32; 2],
) -> Option<crate::komaphone_world_gpu::OwnedLayerOverlay> {
    if !draft.is_long_enough() || view.width == 0 || view.height == 0 || surface_size[0] == 0 || surface_size[1] == 0 {
        return None;
    }
    let end = draft.effective_end_screen();
    if !draft.start_screen[0].is_finite() || !draft.start_screen[1].is_finite() || !end[0].is_finite() || !end[1].is_finite() {
        return None;
    }
    let key = GpuOverlayKey {
        a: [draft.start_screen[0].to_bits(), draft.start_screen[1].to_bits()],
        b: [end[0].to_bits(), end[1].to_bits()],
        weight: draft.screen_width.to_bits(),
        arrow_scale: draft.arrow_scale.to_bits(),
        view: [view.width, view.height],
        surface: surface_size,
        color: draft.color.rgba.map(f32::to_bits),
        options: draft.options.cache_bits(),
        layer: draft.layer,
        preserve_alpha: draft.preserve_alpha,
    };
    let cache_id = Id::unique(GPU_OVERLAY_CACHE_ID);
    if let Some(hit) = ctx.data(|d| d.get_temp::<GpuOverlayCache>(cache_id)).filter(|c| c.key == key) {
        return Some(hit.overlay);
    }
    let sx = f64::from(surface_size[0]) / f64::from(view.width.max(1));
    let sy = f64::from(surface_size[1]) / f64::from(view.height.max(1));
    let max_logical = f64::from(view.width.max(view.height).max(1));
    let scale = (MAX_PREVIEW_SIDE / max_logical).min(sx.max(sy).max(1.0));
    let cw = (f64::from(view.width) * scale).ceil().clamp(1.0, MAX_PREVIEW_SIDE) as u32;
    let ch = (f64::from(view.height) * scale).ceil().clamp(1.0, MAX_PREVIEW_SIDE) as u32;
    let a = (draft.start_screen[0] * scale, draft.start_screen[1] * scale);
    let b = (end[0] * scale, end[1] * scale);
    let (bounds, mask) =
        rasterize_line_mask(a, b, draft.screen_width * scale, draft.arrow_scale * scale, draft.options, GeomRect::from_size(GeomSize::new(cw, ch)))?;
    let r_f = draft.color.rgba[0].clamp(0.0, 1.0);
    let g_f = draft.color.rgba[1].clamp(0.0, 1.0);
    let b_f = draft.color.rgba[2].clamp(0.0, 1.0);
    let opacity = draft.color.rgba[3].clamp(0.0, 1.0);
    let mut premul = Vec::with_capacity(mask.len().saturating_mul(4));
    for m in mask {
        let a_u8 = (f32::from(m) * opacity).round().clamp(0.0, 255.0) as u8;
        let a_f = f32::from(a_u8);
        let r_u8 = (r_f * a_f).round().clamp(0.0, a_f) as u8;
        let g_u8 = (g_f * a_f).round().clamp(0.0, a_f) as u8;
        let b_u8 = (b_f * a_f).round().clamp(0.0, a_f) as u8;
        premul.extend_from_slice(&[r_u8, g_u8, b_u8, a_u8]);
    }
    let screen_rect = [
        (f64::from(bounds.x0) / scale * sx) as f32,
        (f64::from(bounds.y0) / scale * sy) as f32,
        (f64::from(bounds.x1) / scale * sx) as f32,
        (f64::from(bounds.y1) / scale * sy) as f32,
    ];
    let overlay = crate::komaphone_world_gpu::OwnedLayerOverlay {
        layer: draft.layer,
        screen_rect,
        pixel_w: bounds.width(),
        pixel_h: bounds.height(),
        premul_rgba: std::sync::Arc::new(premul),
        preserve_alpha: draft.preserve_alpha,
    };
    ctx.data_mut(|d| d.insert_temp(cache_id, GpuOverlayCache { key, overlay: overlay.clone() }));
    Some(overlay)
}

/// Drop the cached preview texture once no straight-line drag is active.
pub(crate) fn clear_preview_cache(ctx: &Context) {
    let id = Id::unique(PREVIEW_CACHE_ID);
    if ctx.data(|d| d.get_temp::<PreviewCache>(id).is_some()) {
        ctx.data_mut(|d| d.remove::<PreviewCache>(id));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let gpu_id = Id::unique(GPU_OVERLAY_CACHE_ID);
        if ctx.data(|d| d.get_temp::<GpuOverlayCache>(gpu_id).is_some()) {
            ctx.data_mut(|d| d.remove::<GpuOverlayCache>(gpu_id));
        }
    }
}

/// Paint the WYSIWYG live preview of an active straight-line drag over the canvas viewport.
/// When `skip_raster` is `true`, the raster line pixels were already composited inside the canvas
/// at `draft.layer`'s exact z-index, so only faint guides, endpoint anchors, and tooltip draw here.
pub(crate) fn paint_preview(app: &PhotocraftApp, ui: &Ui, painter: &Painter, rect: Rect, skip_raster: bool) {
    let Some(draft) = app.ui.world.line_draft.as_deref() else {
        clear_preview_cache(ui.ctx());
        return;
    };
    if !rect.is_positive() {
        return;
    }
    let end = draft.effective_end_screen();
    let p0 = pos2(rect.left() + draft.start_screen[0] as f32, rect.top() + draft.start_screen[1] as f32);
    let p1 = pos2(rect.left() + end[0] as f32, rect.top() + end[1] as f32);
    if !p0.x.is_finite() || !p0.y.is_finite() || !p1.x.is_finite() || !p1.y.is_finite() {
        return;
    }

    let tokens = Tokens::get(ui.ctx());
    if draft.is_long_enough() {
        if !skip_raster {
            let clip = rect.intersect(painter.clip_rect());
            if clip.is_positive() {
                let key = PreviewKey {
                    a: [draft.start_screen[0].to_bits(), draft.start_screen[1].to_bits()],
                    b: [end[0].to_bits(), end[1].to_bits()],
                    weight: draft.screen_width.to_bits(),
                    arrow_scale: draft.arrow_scale.to_bits(),
                    clip: [clip.min.x.to_bits(), clip.min.y.to_bits(), clip.max.x.to_bits(), clip.max.y.to_bits()],
                    color: draft.color.rgba.map(f32::to_bits),
                    options: draft.options.cache_bits(),
                };
                let cache_id = Id::unique(PREVIEW_CACHE_ID);
                let cached = ui.ctx().data(|d| d.get_temp::<PreviewCache>(cache_id)).filter(|c| c.key == key);
                let entry = cached.or_else(|| {
                    let scale = (MAX_PREVIEW_SIDE / f64::from(clip.width().max(clip.height()).max(1.0))).min(1.0);
                    let cw = (f64::from(clip.width()) * scale).ceil().clamp(1.0, MAX_PREVIEW_SIDE) as u32;
                    let ch = (f64::from(clip.height()) * scale).ceil().clamp(1.0, MAX_PREVIEW_SIDE) as u32;
                    let ox = f64::from(clip.left() - rect.left());
                    let oy = f64::from(clip.top() - rect.top());
                    let a = ((draft.start_screen[0] - ox) * scale, (draft.start_screen[1] - oy) * scale);
                    let b = ((end[0] - ox) * scale, (end[1] - oy) * scale);
                    let (bounds, mask) = rasterize_line_mask(
                        a,
                        b,
                        draft.screen_width * scale,
                        draft.arrow_scale * scale,
                        draft.options,
                        GeomRect::from_size(GeomSize::new(cw, ch)),
                    )?;
                    let ch_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                    let r = ch_u8(draft.color.rgba[0]);
                    let g = ch_u8(draft.color.rgba[1]);
                    let bl = ch_u8(draft.color.rgba[2]);
                    let opacity = draft.color.rgba[3].clamp(0.0, 1.0);
                    let mut rgba = Vec::with_capacity(mask.len().saturating_mul(4));
                    for m in mask {
                        let alpha = (f32::from(m) * opacity).round().clamp(0.0, 255.0) as u8;
                        rgba.extend_from_slice(&[r, g, bl, alpha]);
                    }
                    let texture = ui.ctx().load_texture(
                        "world-line-drag",
                        ColorImage::from_rgba_unmultiplied([bounds.width() as usize, bounds.height() as usize], &rgba),
                        TextureOptions::LINEAR,
                    );
                    let to_screen = |x: i32, y: i32| clip.min + vec2((f64::from(x) / scale) as f32, (f64::from(y) / scale) as f32);
                    Some(PreviewCache { key, image_rect: Rect::from_min_max(to_screen(bounds.x0, bounds.y0), to_screen(bounds.x1, bounds.y1)), texture })
                });
                if let Some(cache) = entry {
                    painter.image(cache.texture.id(), cache.image_rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
                    ui.ctx().data_mut(|d| d.insert_temp(cache_id, cache));
                }
            }
        }
        // Subtle contrasting endpoint anchors and accent centerline guide (when very faint).
        if draft.color.rgba[3] < 0.15 {
            painter.extend(crate::tool_feedback::contrast_path(vec![p0, p1], false, tokens.accent));
        }
    }

    let [dark, light] = Tokens::cursor_outline();
    for pt in [p0, p1] {
        if rect.expand(4.0).contains(pt) {
            painter.circle_filled(pt, 2.5, light);
            painter.circle_stroke(pt, 2.5, Stroke::new(1.0, dark));
        }
    }

    let alpha_locked = draft.preserve_alpha || super::layer_meta(app, draft.layer).is_some_and(|l| l.lock_alpha);
    let text = line_readout_text(draft, alpha_locked);
    let safe_bounds = if rect.width() > 24.0 && rect.height() > 24.0 { rect.shrink(6.0) } else { rect };
    let est_w = if alpha_locked { 268.0 } else { 176.0 };
    let anchor_pos = (p1 + vec2(14.0, 16.0)).clamp(safe_bounds.min, (safe_bounds.max - vec2(est_w, 26.0)).max(safe_bounds.min));
    Area::new(Id::unique(READOUT_AREA_ID)).order(Order::Tooltip).fixed_pos(anchor_pos).interactable(false).constrain_to(safe_bounds).show(ui.ctx(), |ui| {
        Frame::NONE.fill(tokens.card).stroke(Stroke::new(1.0, tokens.card_border)).corner_radius(tokens.radius_sm).inner_margin(Margin::symmetric(8, 3)).show(
            ui,
            |ui| {
                ui.add(Label::new(RichText::new(text).font(crate::theme::mono(11.0)).color(tokens.text)).extend().selectable(false));
            },
        );
    });
}

pub(super) fn line_readout_text(draft: &LineDraft, alpha_locked: bool) -> String {
    let (len, angle) = draft.length_and_angle_deg();
    let mut text = if draft.reposition {
        format!("{} px \u{00b7} {:.0}\u{00b0} \u{00b7} Moving", len.round() as i64, angle)
    } else if draft.modifiers.shift {
        format!("{} px \u{00b7} {:.0}\u{00b0} \u{00b7} Snapped", len.round() as i64, angle)
    } else {
        format!("{} px \u{00b7} {:.1}\u{00b0}", len.round() as i64, angle)
    };
    if alpha_locked {
        text.push_str(" \u{00b7} Alpha locked");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_default_and_sanitize() {
        let mut opts = WorldLineOptions::default();
        assert_eq!(opts.weight, 3.0);
        assert_eq!(opts.opacity, 1.0);
        assert_eq!(opts.style, WorldLineStyle::Solid);
        assert_eq!(opts.cap, WorldLineCap::Round);
        assert!(opts.uses_stroke());
        assert!(!opts.has_arrows());
        assert_eq!(opts.arrows_label(), "Arrows");

        opts.weight = f32::NAN;
        opts.opacity = 5.0;
        opts.arrow_width = -10.0;
        opts.arrow_length = f32::INFINITY;
        opts.arrow_concavity = 250.0;
        opts.sanitize();
        assert_eq!(opts.weight, DEFAULT_LINE_WEIGHT);
        assert_eq!(opts.opacity, 1.0);
        assert_eq!(opts.arrow_width, 1.0);
        assert_eq!(opts.arrow_length, DEFAULT_ARROW_LENGTH);
        assert_eq!(opts.arrow_concavity, 100.0);
    }

    #[test]
    fn uses_stroke_only_for_plain_solid_round_lines() {
        let base = WorldLineOptions::default();
        assert!(base.uses_stroke());
        assert!(!WorldLineOptions { style: WorldLineStyle::Dashed, ..base }.uses_stroke());
        assert!(!WorldLineOptions { style: WorldLineStyle::Dotted, ..base }.uses_stroke());
        assert!(!WorldLineOptions { cap: WorldLineCap::Flat, ..base }.uses_stroke());
        assert!(!WorldLineOptions { cap: WorldLineCap::Square, ..base }.uses_stroke());
        assert!(!WorldLineOptions { arrow_start: true, ..base }.uses_stroke());
        assert!(!WorldLineOptions { arrow_end: true, ..base }.uses_stroke());
    }

    #[test]
    fn snap_line_end_45_preserves_length_and_handles_non_finite() {
        let s = [10.0, 20.0];
        let e = [110.0, 23.0];
        let snapped = snap_line_end_45(s, e);
        assert!((snapped[1] - 20.0).abs() < 1e-6);
        let orig_len = (e[0] - s[0]).hypot(e[1] - s[1]);
        let snap_len = (snapped[0] - s[0]).hypot(snapped[1] - s[1]);
        assert!((orig_len - snap_len).abs() < 1e-6);

        let diag = snap_line_end_45([0.0, 0.0], [100.0, 92.0]);
        assert!((diag[0] - diag[1]).abs() < 1e-6 && diag[0] > 90.0);

        assert_eq!(snap_line_end_45(s, s), s);
        assert_eq!(snap_line_end_45(s, [f64::NAN, 1.0]), s);
    }

    #[test]
    fn step_line_weight_matches_brush_step_and_clamps() {
        assert_eq!(step_line_weight(1.0, false), 1.0);
        assert_eq!(step_line_weight(1.0, true), 2.0);
        assert_eq!(step_line_weight(2.0, false), 1.0);
        assert_eq!(step_line_weight(20.0, true), 25.0);
        assert_eq!(step_line_weight(25.0, false), 20.0);
        assert_eq!(step_line_weight(MAX_BRUSH_SIZE, true), MAX_BRUSH_SIZE);
        assert_eq!(step_line_weight(f32::NAN, true), 4.0);
    }

    #[test]
    fn rasterize_line_mask_handles_all_styles_caps_and_arrows() {
        let canvas = GeomRect::from_size(GeomSize::new(200, 100));
        for style in [WorldLineStyle::Solid, WorldLineStyle::Dashed, WorldLineStyle::Dotted] {
            for cap in [WorldLineCap::Round, WorldLineCap::Flat, WorldLineCap::Square] {
                for (arrow_start, arrow_end) in [(false, false), (true, false), (false, true), (true, true)] {
                    let opts = WorldLineOptions { weight: 6.0, opacity: 0.5, style, cap, arrow_start, arrow_end, ..Default::default() };
                    let (bounds, mask) = rasterize_line_mask((20.0, 50.0), (180.0, 50.0), 6.0, 1.0, opts, canvas)
                        .unwrap_or_else(|| panic!("expected mask for {style:?} {cap:?} ({arrow_start},{arrow_end})"));
                    assert!(!bounds.is_empty());
                    assert!(mask.iter().any(|&v| v == 255), "expected full-coverage core pixel for {style:?} {cap:?}");
                }
            }
        }
        // Very short dashed double-arrow never panics or inverts.
        let short_opts = WorldLineOptions {
            weight: 4.0,
            style: WorldLineStyle::Dashed,
            arrow_start: true,
            arrow_end: true,
            arrow_width: 40.0,
            arrow_length: 40.0,
            ..Default::default()
        };
        let _ = rasterize_line_mask((50.0, 50.0), (54.0, 50.0), 4.0, 1.0, short_opts, canvas);
        // Non-finite weight returns None cleanly.
        assert!(rasterize_line_mask((10.0, 10.0), (90.0, 10.0), f64::NAN, 1.0, WorldLineOptions::default(), canvas).is_none());
    }

    #[test]
    fn dashed_line_contains_gaps_between_dashes() {
        let canvas = GeomRect::from_size(GeomSize::new(300, 40));
        let opts = WorldLineOptions { weight: 6.0, style: WorldLineStyle::Dashed, cap: WorldLineCap::Flat, ..Default::default() };
        let (bounds, mask) = rasterize_line_mask((10.0, 20.0), (290.0, 20.0), 6.0, 1.0, opts, canvas).unwrap();
        let mid_y = (20 - bounds.y0) as usize;
        let w = bounds.width() as usize;
        let row = &mask[mid_y * w..(mid_y + 1) * w];
        let solid_px = row.iter().filter(|&&v| v > 200).count();
        let gap_px = row.iter().filter(|&&v| v == 0).count();
        assert!(solid_px > 50 && gap_px > 20, "expected visible dashes and gaps: solid={solid_px} gap={gap_px}");
    }
}
