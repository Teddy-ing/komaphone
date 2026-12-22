//! Shared Canvas geometric shape tools (Rectangle/Square, Triangle, Ellipse/Circle):
//! options, transient rubber-band drag state, vector mask rasterization (reusing
//! `photocraft_vector::CompiledShape` for crisp edges, joins, dashes, and rounded corners),
//! and live WYSIWYG preview.
//!
//! Every completed shape commits atomically as a single `PatchKind::Fill` `RasterPatch` with an
//! anti-aliased `Gray8` coverage mask composited once at the requested opacity (zero wire or
//! schema version bumps, 1-step author-local undo, full overview summary visibility).

use egui::{
    Area, Color32, ColorImage, Context, Frame, Id, Label, Margin, Modifiers, Order, Painter, Pos2, Rect, RichText, Stroke, TextureHandle, TextureOptions, Ui,
    pos2, vec2,
};
use photocraft_doc::{Color, Fill, LineCap, LineJoin, Path, ShapeLayer, ShapeStroke, StrokeAlign, Subpath};
use photocraft_engine::scene::{
    self, CanvasId, RegionKey, Srgba, Viewport, Wide, coordinates,
    shared::{PatchId, PatchKind, RasterPatch},
};
use photocraft_engine::world_flood_fill::encode_gray8_png;
use photocraft_geom::{Rect as GeomRect, Size as GeomSize};
use photocraft_paint::MAX_BRUSH_SIZE;
use photocraft_vector::CompiledShape;
use serde::{Deserialize, Serialize};

use super::PhotocraftApp;
use super::line::WorldLineStyle;
use crate::theme::Tokens;

pub(crate) const DEFAULT_SHAPE_STROKE_WIDTH: f32 = 3.0;
pub(crate) const DEFAULT_SHAPE_OPACITY: f32 = 1.0;
pub(crate) const DEFAULT_CORNER_RADIUS: f32 = 0.0;
pub(crate) const MAX_CORNER_RADIUS: f32 = 1000.0;

const MIN_SHAPE_SIDE_PX: f64 = 1.0;
const PATCH_PADDING_PX: f64 = 2.0;
const MAX_PREVIEW_SIDE: f64 = 1024.0;
const MAX_PATCH_LOCAL_SIZE: f64 = 8192.0;
const SHAPE_MITER_LIMIT: f32 = 4.0;
/// Height / base ratio of an exact equilateral triangle (`sqrt(3) / 2`).
const EQUILATERAL_HEIGHT_RATIO: f64 = 0.866_025_403_784_438_6;
const PREVIEW_CACHE_ID: &str = "world-shape-drag-render";
#[cfg(not(target_arch = "wasm32"))]
const GPU_OVERLAY_CACHE_ID: &str = "world-shape-drag-gpu-overlay";
const READOUT_AREA_ID: &str = "world-shape-drag-readout";

/// Which geometric primitive a Shared Canvas shape tool draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorldShapeKind {
    Rectangle,
    Triangle,
    Ellipse,
}

impl WorldShapeKind {
    pub(crate) fn supports_corner_radius(self) -> bool {
        matches!(self, Self::Rectangle | Self::Triangle)
    }

    pub(crate) fn supports_joins(self) -> bool {
        matches!(self, Self::Rectangle | Self::Triangle)
    }

    pub(crate) fn shift_label(self) -> &'static str {
        match self {
            Self::Rectangle => "Square",
            Self::Triangle => "Equilateral",
            Self::Ellipse => "Circle",
        }
    }

    fn cache_bit(self) -> u32 {
        match self {
            Self::Rectangle => 0,
            Self::Triangle => 1,
            Self::Ellipse => 2,
        }
    }
}

/// Whether a Shared Canvas shape commits as a stroked outline or a solid filled interior.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldShapeMode {
    #[default]
    Outline,
    Fill,
}

/// Corner join style for outlined Rectangle and Triangle shapes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorldShapeJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

impl WorldShapeJoin {
    pub(crate) fn to_doc(self) -> LineJoin {
        match self {
            Self::Miter => LineJoin::Miter,
            Self::Round => LineJoin::Round,
            Self::Bevel => LineJoin::Bevel,
        }
    }
}

/// Persisted-friendly options shared by Shared Canvas Rectangle, Triangle, and Ellipse tools.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorldShapeOptions {
    pub mode: WorldShapeMode,
    pub stroke_width: f32,
    pub opacity: f32,
    pub style: WorldLineStyle,
    pub join: WorldShapeJoin,
    pub corner_radius: f32,
}

impl Default for WorldShapeOptions {
    fn default() -> Self {
        Self {
            mode: WorldShapeMode::Outline,
            stroke_width: DEFAULT_SHAPE_STROKE_WIDTH,
            opacity: DEFAULT_SHAPE_OPACITY,
            style: WorldLineStyle::Solid,
            join: WorldShapeJoin::Miter,
            corner_radius: DEFAULT_CORNER_RADIUS,
        }
    }
}

impl WorldShapeOptions {
    /// Clamp numeric values into valid finite ranges (defends against hand-edited persisted JSON).
    pub(crate) fn sanitize(&mut self) {
        self.stroke_width = clamp_finite(self.stroke_width, 1.0, MAX_BRUSH_SIZE, DEFAULT_SHAPE_STROKE_WIDTH);
        self.opacity = clamp_finite(self.opacity, 0.0, 1.0, DEFAULT_SHAPE_OPACITY);
        self.corner_radius = clamp_finite(self.corner_radius, 0.0, MAX_CORNER_RADIUS, DEFAULT_CORNER_RADIUS);
    }

    fn effective_cap(self) -> LineCap {
        if self.style == WorldLineStyle::Dotted { LineCap::Round } else { LineCap::Butt }
    }

    fn cache_bits(self, kind: WorldShapeKind) -> [u32; 5] {
        let mode_bit = match self.mode {
            WorldShapeMode::Outline => 0,
            WorldShapeMode::Fill => 1,
        };
        let style_bits = match self.style {
            WorldLineStyle::Solid => 0,
            WorldLineStyle::Dashed => 1,
            WorldLineStyle::Dotted => 2,
        };
        let join_bits = match self.join {
            WorldShapeJoin::Miter => 0,
            WorldShapeJoin::Round => 1,
            WorldShapeJoin::Bevel => 2,
        };
        let flags = kind.cache_bit() | (mode_bit << 3) | (style_bits << 5) | (join_bits << 8);
        [self.stroke_width.to_bits(), self.opacity.to_bits(), self.corner_radius.to_bits(), flags, 0]
    }
}

fn clamp_finite(value: f32, min: f32, max: f32, fallback: f32) -> f32 {
    if value.is_finite() { value.clamp(min, max) } else { fallback }
}

/// Compute the normalized bounding box `[x, y, w, h]` for a shape drag in viewport-local logical
/// points. `Shift` constrains proportions (square, equilateral triangle, circle); `Alt` expands
/// symmetrically around `start`. Returns `None` for non-finite input or dimensions under `1 px`.
pub(crate) fn compute_shape_rect(kind: WorldShapeKind, start: [f64; 2], end: [f64; 2], modifiers: Modifiers) -> Option<[f64; 4]> {
    if !start[0].is_finite() || !start[1].is_finite() || !end[0].is_finite() || !end[1].is_finite() {
        return None;
    }
    let mut dx = end[0] - start[0];
    let mut dy = end[1] - start[1];
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }
    if modifiers.shift {
        let m = dx.abs().max(dy.abs());
        let sx = if dx < 0.0 { -1.0 } else { 1.0 };
        let sy = if dy < 0.0 { -1.0 } else { 1.0 };
        dx = m * sx;
        dy = match kind {
            WorldShapeKind::Rectangle | WorldShapeKind::Ellipse => m * sy,
            WorldShapeKind::Triangle => (m * EQUILATERAL_HEIGHT_RATIO) * sy,
        };
    }
    let (x0, y0, w, h) = if modifiers.alt {
        let ax = dx.abs();
        let ay = dy.abs();
        (start[0] - ax, start[1] - ay, ax * 2.0, ay * 2.0)
    } else {
        (start[0].min(start[0] + dx), start[1].min(start[1] + dy), dx.abs(), dy.abs())
    };
    if !x0.is_finite() || !y0.is_finite() || !w.is_finite() || !h.is_finite() || w < MIN_SHAPE_SIDE_PX || h < MIN_SHAPE_SIDE_PX {
        return None;
    }
    Some([x0, y0, w, h])
}

/// Transient rubber-band drag state for an in-progress Shared Canvas geometric shape.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShapeDraft {
    pub account: photocraft_engine::worlds::Account,
    pub canvas: CanvasId,
    pub layer: u8,
    pub preserve_alpha: bool,
    pub kind: WorldShapeKind,
    pub viewport: Viewport,
    /// Anchor and live corner in logical points relative to the `world.drawing` viewport origin.
    pub start_screen: [f64; 2],
    pub end_screen: [f64; 2],
    pub last_pointer_screen: [f64; 2],
    pub modifiers: Modifiers,
    /// `Space` held mid-drag repositions the whole shape without panning the canvas.
    pub reposition: bool,
    /// Outline stroke thickness in logical screen points at drag start.
    pub screen_width: f64,
    /// Corner radius scale factor (`1.0` for screen width; zoom ratio when canvas-width-locked).
    pub radius_scale: f64,
    /// Shape RGBA (`rgba[3]` carries `options.opacity`).
    pub color: Srgba,
    pub options: WorldShapeOptions,
}

impl ShapeDraft {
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

    pub(crate) fn effective_rect_screen(&self) -> Option<[f64; 4]> {
        compute_shape_rect(self.kind, self.start_screen, self.end_screen, self.modifiers)
    }

    pub(crate) fn effective_corner_radius_screen(&self) -> f64 {
        if !self.kind.supports_corner_radius() {
            return 0.0;
        }
        let r = f64::from(self.options.corner_radius.max(0.0)) * self.radius_scale.max(0.0);
        if r.is_finite() { r } else { 0.0 }
    }
}

fn white_fill() -> Fill {
    Fill::Solid(Color::rgba(1.0, 1.0, 1.0, 1.0))
}

fn build_shape_path(kind: WorldShapeKind, rect: [f64; 4], corner_radius: f64) -> Path {
    let [x, y, w, h] = rect;
    let r = if corner_radius.is_finite() && corner_radius > 0.0 { corner_radius } else { 0.0 };
    match kind {
        WorldShapeKind::Rectangle => photocraft_vector::shapes::rounded_rect(x, y, w, h, [r; 4]),
        WorldShapeKind::Triangle => {
            let pts = [(x + w * 0.5, y), (x + w, y + h), (x, y + h)];
            let path = Path::new(vec![Subpath::polygon(&pts)]);
            if r > 0.0 { photocraft_vector::shapes::round_corners(path, r) } else { path }
        }
        WorldShapeKind::Ellipse => photocraft_vector::shapes::ellipse(x, y, w, h),
    }
}

fn build_shape_mask_layer(kind: WorldShapeKind, rect: [f64; 4], stroke_width: f64, corner_radius: f64, mut options: WorldShapeOptions) -> Option<ShapeLayer> {
    options.sanitize();
    let [x, y, w, h] = rect;
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w < MIN_SHAPE_SIDE_PX || h < MIN_SHAPE_SIDE_PX {
        return None;
    }
    let path = build_shape_path(kind, rect, corner_radius);
    match options.mode {
        WorldShapeMode::Fill => Some(ShapeLayer { path, fill: Some(white_fill()), stroke: None, ..Default::default() }),
        WorldShapeMode::Outline => {
            if !stroke_width.is_finite() || stroke_width <= 0.0 {
                return None;
            }
            let dashes = match options.style {
                WorldLineStyle::Solid => Vec::new(),
                WorldLineStyle::Dashed => vec![4.0, 2.0],
                WorldLineStyle::Dotted => vec![0.0, 2.0],
            };
            let join = if kind.supports_joins() { options.join.to_doc() } else { LineJoin::Round };
            Some(ShapeLayer {
                path,
                fill: None,
                stroke: Some(ShapeStroke {
                    width: stroke_width as f32,
                    paint: white_fill(),
                    opacity: 1.0,
                    align: StrokeAlign::Center,
                    cap: options.effective_cap(),
                    join,
                    miter_limit: SHAPE_MITER_LIMIT,
                    dashes,
                    dash_offset: 0.0,
                }),
                ..Default::default()
            })
        }
    }
}

/// Rasterize the shape into a tightly bounded `Gray8` coverage mask inside `canvas`.
/// Returns `(pixel_bounds, gray8_bytes)` in row-major order.
pub(crate) fn rasterize_shape_mask(
    kind: WorldShapeKind,
    rect: [f64; 4],
    stroke_width: f64,
    corner_radius: f64,
    options: WorldShapeOptions,
    canvas: GeomRect,
) -> Option<(GeomRect, Vec<u8>)> {
    if canvas.is_empty() {
        return None;
    }
    let layer = build_shape_mask_layer(kind, rect, stroke_width, corner_radius, options)?;
    let cs = CompiledShape::new(&layer, photocraft_vector::DEFAULT_TOLERANCE, canvas);
    let bounds = cs.bounds()?.intersect(&canvas);
    if bounds.is_empty() {
        return None;
    }
    let bw = bounds.width() as usize;
    let bh = bounds.height() as usize;
    let total = bw.checked_mul(bh)?;
    let rgba = cs.render_rgba(bounds);
    let mut mask = vec![0u8; total];
    let mut any_nonzero = false;
    for (dst, px) in mask.iter_mut().zip(&rgba) {
        let a_u8 = (px[3].clamp(0.0, 1.0) * 255.0).round() as u8;
        if a_u8 > 0 {
            *dst = a_u8;
            any_nonzero = true;
        }
    }
    any_nonzero.then_some((bounds, mask))
}

/// Conservative viewport-local bounding box `[min_x, min_y, max_x, max_y]` covering the shape and
/// any miter/bevel/round outline stroke overhang.
fn conservative_bounds(kind: WorldShapeKind, rect: [f64; 4], stroke_width: f64, corner_radius: f64, options: WorldShapeOptions) -> Option<[f64; 4]> {
    let [x, y, w, h] = rect;
    if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let margin = match options.mode {
        WorldShapeMode::Fill => PATCH_PADDING_PX,
        WorldShapeMode::Outline => {
            if !stroke_width.is_finite() || stroke_width <= 0.0 {
                return None;
            }
            if kind.supports_joins() && options.join == WorldShapeJoin::Miter && corner_radius <= 0.0 {
                stroke_width * 0.5 * f64::from(SHAPE_MITER_LIMIT) + PATCH_PADDING_PX
            } else {
                stroke_width * 0.75 + PATCH_PADDING_PX
            }
        }
    };
    if !margin.is_finite() {
        return None;
    }
    Some([x - margin, y - margin, x + w + margin, y + h + margin])
}

pub(crate) type ShapePatchAsset = (scene::shared::media::AssetHash, Vec<u8>);
pub(crate) type ShapePatchOutput = (RasterPatch, Vec<ShapePatchAsset>);

/// Build a validated `PatchKind::Fill` [`RasterPatch`] and its Gray8 PNG blob for a completed shape.
pub(crate) fn build_shape_patch(draft: &ShapeDraft, patch_id: PatchId, pixels_per_point: f32) -> Result<ShapePatchOutput, String> {
    let Some(rect) = draft.effective_rect_screen() else {
        return Err("Shape is too small".into());
    };
    let corner_radius = draft.effective_corner_radius_screen();
    let Some([min_x, min_y, max_x, max_y]) = conservative_bounds(draft.kind, rect, draft.screen_width, corner_radius, draft.options) else {
        return Err("Shape coordinates are invalid".into());
    };
    let bx0 = min_x.floor();
    let by0 = min_y.floor();
    let raw_w = (max_x.ceil() - bx0).max(1.0);
    let raw_h = (max_y.ceil() - by0).max(1.0);
    if !raw_w.is_finite() || !raw_h.is_finite() {
        return Err("Shape bounds overflow".into());
    }
    let max_side_f = f64::from(scene::shared::patch::MAX_PATCH_SIDE);
    let dpi = f64::from(clamp_finite(pixels_per_point, 1.0, 2.0, 1.0));
    let desired_scale = if raw_w * raw_h <= 512.0 * 512.0 { dpi.max(2.0) } else { dpi };
    let scale = (max_side_f / raw_w.max(raw_h)).min(desired_scale);
    if !scale.is_finite() || scale <= 0.0 {
        return Err("Shape scale is invalid".into());
    }
    let canvas_w = (raw_w * scale).ceil().clamp(1.0, max_side_f) as u32;
    let canvas_h = (raw_h * scale).ceil().clamp(1.0, max_side_f) as u32;
    let canvas = GeomRect::from_size(GeomSize::new(canvas_w, canvas_h));

    let local_rect = [(rect[0] - bx0) * scale, (rect[1] - by0) * scale, rect[2] * scale, rect[3] * scale];
    let Some((tight, mask)) = rasterize_shape_mask(draft.kind, local_rect, draft.screen_width * scale, corner_radius * scale, draft.options, canvas) else {
        return Err("Shape produced no visible pixels".into());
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
        return Err("This shape exceeds the canvas patch limit at this scale. Draw a smaller shape or zoom in.".into());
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
    rect: [u64; 4],
    stroke_width: u64,
    corner_radius: u64,
    clip: [u32; 4],
    color: [u32; 4],
    options: [u32; 5],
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
    rect: [u64; 4],
    stroke_width: u64,
    corner_radius: u64,
    view: [u32; 2],
    surface: [u32; 2],
    color: [u32; 4],
    options: [u32; 5],
    layer: u8,
    preserve_alpha: bool,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
struct GpuOverlayCache {
    key: GpuOverlayKey,
    overlay: crate::komaphone_world_gpu::OwnedLayerOverlay,
}

/// Rasterize an active `ShapeDraft` into a premultiplied RGBA8 buffer positioned in physical
/// canvas surface pixels so `WorldGpu` / `CpuTilePresenter` composite it at `draft.layer`'s
/// exact z-index with live blend mode, layer opacity, and `preserve_alpha` / `lock_alpha`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn raster_overlay_for_gpu(
    draft: &ShapeDraft,
    ctx: &Context,
    view: &Viewport,
    surface_size: [u32; 2],
) -> Option<crate::komaphone_world_gpu::OwnedLayerOverlay> {
    if view.width == 0 || view.height == 0 || surface_size[0] == 0 || surface_size[1] == 0 {
        return None;
    }
    let sr = draft.effective_rect_screen()?;
    let corner_radius = draft.effective_corner_radius_screen();
    let key = GpuOverlayKey {
        rect: sr.map(f64::to_bits),
        stroke_width: draft.screen_width.to_bits(),
        corner_radius: corner_radius.to_bits(),
        view: [view.width, view.height],
        surface: surface_size,
        color: draft.color.rgba.map(f32::to_bits),
        options: draft.options.cache_bits(draft.kind),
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
    let local_rect = [sr[0] * scale, sr[1] * scale, sr[2] * scale, sr[3] * scale];
    let (bounds, mask) = rasterize_shape_mask(
        draft.kind,
        local_rect,
        draft.screen_width * scale,
        corner_radius * scale,
        draft.options,
        GeomRect::from_size(GeomSize::new(cw, ch)),
    )?;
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

/// Drop the cached preview texture once no geometric shape drag is active.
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

fn faint_outline_points(kind: WorldShapeKind, rect: Rect) -> Vec<Pos2> {
    match kind {
        WorldShapeKind::Rectangle => vec![rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom()],
        WorldShapeKind::Triangle => vec![pos2(rect.center().x, rect.top()), rect.right_bottom(), rect.left_bottom()],
        WorldShapeKind::Ellipse => {
            const STEPS: usize = 48;
            let c = rect.center();
            let rx = rect.width() * 0.5;
            let ry = rect.height() * 0.5;
            (0..STEPS)
                .map(|i| {
                    let a = std::f32::consts::TAU * (i as f32) / (STEPS as f32);
                    pos2(c.x + rx * a.cos(), c.y + ry * a.sin())
                })
                .collect()
        }
    }
}

/// Paint the WYSIWYG live preview of an active geometric shape drag over the canvas viewport.
/// When `skip_raster` is `true`, the raster shape pixels were already composited inside the canvas
/// at `draft.layer`'s exact z-index, so only faint guides, anchor dots, and tooltip draw here.
pub(crate) fn paint_preview(app: &PhotocraftApp, ui: &Ui, painter: &Painter, rect: Rect, skip_raster: bool) {
    let Some(draft) = app.ui.world.shape_draft.as_deref() else {
        clear_preview_cache(ui.ctx());
        return;
    };
    if !rect.is_positive() {
        return;
    }
    let start_pos = pos2(rect.left() + draft.start_screen[0] as f32, rect.top() + draft.start_screen[1] as f32);
    let end_pos = pos2(rect.left() + draft.end_screen[0] as f32, rect.top() + draft.end_screen[1] as f32);
    if !start_pos.x.is_finite() || !start_pos.y.is_finite() || !end_pos.x.is_finite() || !end_pos.y.is_finite() {
        return;
    }

    let tokens = Tokens::get(ui.ctx());
    let shape_rect = draft.effective_rect_screen();
    let corner_radius = draft.effective_corner_radius_screen();

    if let Some(sr) = shape_rect {
        if !skip_raster {
            let clip = rect.intersect(painter.clip_rect());
            if clip.is_positive() {
                let key = PreviewKey {
                    rect: sr.map(f64::to_bits),
                    stroke_width: draft.screen_width.to_bits(),
                    corner_radius: corner_radius.to_bits(),
                    clip: [clip.min.x.to_bits(), clip.min.y.to_bits(), clip.max.x.to_bits(), clip.max.y.to_bits()],
                    color: draft.color.rgba.map(f32::to_bits),
                    options: draft.options.cache_bits(draft.kind),
                };
                let cache_id = Id::unique(PREVIEW_CACHE_ID);
                let cached = ui.ctx().data(|d| d.get_temp::<PreviewCache>(cache_id)).filter(|c| c.key == key);
                let entry = cached.or_else(|| {
                    let scale = (MAX_PREVIEW_SIDE / f64::from(clip.width().max(clip.height()).max(1.0))).min(1.0);
                    let cw = (f64::from(clip.width()) * scale).ceil().clamp(1.0, MAX_PREVIEW_SIDE) as u32;
                    let ch = (f64::from(clip.height()) * scale).ceil().clamp(1.0, MAX_PREVIEW_SIDE) as u32;
                    let ox = f64::from(clip.left() - rect.left());
                    let oy = f64::from(clip.top() - rect.top());
                    let local_rect = [(sr[0] - ox) * scale, (sr[1] - oy) * scale, sr[2] * scale, sr[3] * scale];
                    let (bounds, mask) = rasterize_shape_mask(
                        draft.kind,
                        local_rect,
                        draft.screen_width * scale,
                        corner_radius * scale,
                        draft.options,
                        GeomRect::from_size(GeomSize::new(cw, ch)),
                    )?;
                    let ch_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
                    let r = ch_u8(draft.color.rgba[0]);
                    let g = ch_u8(draft.color.rgba[1]);
                    let b = ch_u8(draft.color.rgba[2]);
                    let opacity = draft.color.rgba[3].clamp(0.0, 1.0);
                    let mut rgba = Vec::with_capacity(mask.len().saturating_mul(4));
                    for m in mask {
                        let alpha = (f32::from(m) * opacity).round().clamp(0.0, 255.0) as u8;
                        rgba.extend_from_slice(&[r, g, b, alpha]);
                    }
                    let texture = ui.ctx().load_texture(
                        "world-shape-drag",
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
        if draft.color.rgba[3] < 0.15 {
            let sr_screen = Rect::from_min_size(pos2(rect.left() + sr[0] as f32, rect.top() + sr[1] as f32), vec2(sr[2] as f32, sr[3] as f32));
            painter.extend(crate::tool_feedback::contrast_path(faint_outline_points(draft.kind, sr_screen), true, tokens.accent));
        }
    }

    let [dark, light] = Tokens::cursor_outline();
    if rect.expand(4.0).contains(start_pos) {
        painter.circle_filled(start_pos, 2.5, light);
        painter.circle_stroke(start_pos, 2.5, Stroke::new(1.0, dark));
    }

    let alpha_locked = draft.preserve_alpha || super::layer_meta(app, draft.layer).is_some_and(|l| l.lock_alpha);
    let text = shape_readout_text(draft, shape_rect, alpha_locked);
    let safe_bounds = if rect.width() > 24.0 && rect.height() > 24.0 { rect.shrink(6.0) } else { rect };
    let est_w = if alpha_locked { 296.0 } else { 210.0 };
    let anchor_pos = (end_pos + vec2(14.0, 16.0)).clamp(safe_bounds.min, (safe_bounds.max - vec2(est_w, 26.0)).max(safe_bounds.min));
    Area::new(Id::unique(READOUT_AREA_ID)).order(Order::Tooltip).fixed_pos(anchor_pos).interactable(false).constrain_to(safe_bounds).show(ui.ctx(), |ui| {
        Frame::NONE.fill(tokens.card).stroke(Stroke::new(1.0, tokens.card_border)).corner_radius(tokens.radius_sm).inner_margin(Margin::symmetric(8, 3)).show(
            ui,
            |ui| {
                ui.add(Label::new(RichText::new(text).font(crate::theme::mono(11.0)).color(tokens.text)).extend().selectable(false));
            },
        );
    });
}

pub(super) fn shape_readout_text(draft: &ShapeDraft, shape_rect: Option<[f64; 4]>, alpha_locked: bool) -> String {
    let (w_px, h_px) = shape_rect.map_or((0i64, 0i64), |sr| (sr[2].round() as i64, sr[3].round() as i64));
    let mut text = format!("{w_px} \u{00d7} {h_px} px");
    if draft.reposition {
        text.push_str(" \u{00b7} Moving");
    } else {
        if draft.modifiers.shift {
            text.push_str(" \u{00b7} ");
            text.push_str(draft.kind.shift_label());
        }
        if draft.modifiers.alt {
            text.push_str(" \u{00b7} Center");
        }
    }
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
        let mut opts = WorldShapeOptions::default();
        assert_eq!(opts.mode, WorldShapeMode::Outline);
        assert_eq!(opts.stroke_width, 3.0);
        assert_eq!(opts.opacity, 1.0);
        assert_eq!(opts.style, WorldLineStyle::Solid);
        assert_eq!(opts.join, WorldShapeJoin::Miter);
        assert_eq!(opts.corner_radius, 0.0);

        opts.stroke_width = f32::NAN;
        opts.opacity = -2.0;
        opts.corner_radius = 99_999.0;
        opts.sanitize();
        assert_eq!(opts.stroke_width, DEFAULT_SHAPE_STROKE_WIDTH);
        assert_eq!(opts.opacity, 0.0);
        assert_eq!(opts.corner_radius, MAX_CORNER_RADIUS);
    }

    #[test]
    fn compute_shape_rect_handles_free_shift_alt_and_non_finite() {
        // Free drag down-right and up-left.
        let r = compute_shape_rect(WorldShapeKind::Rectangle, [10.0, 20.0], [110.0, 80.0], Modifiers::NONE).unwrap();
        assert_eq!(r, [10.0, 20.0, 100.0, 60.0]);
        let r_rev = compute_shape_rect(WorldShapeKind::Rectangle, [110.0, 80.0], [10.0, 20.0], Modifiers::NONE).unwrap();
        assert_eq!(r_rev, [10.0, 20.0, 100.0, 60.0]);

        // Shift constrains Rectangle and Ellipse to 1:1 squares.
        for kind in [WorldShapeKind::Rectangle, WorldShapeKind::Ellipse] {
            let sq = compute_shape_rect(kind, [10.0, 20.0], [110.0, 50.0], Modifiers::SHIFT).unwrap();
            assert!((sq[2] - 100.0).abs() < 1e-6 && (sq[3] - 100.0).abs() < 1e-6, "{kind:?}: {sq:?}");
        }

        // Shift constrains Triangle to exact equilateral proportions (all 3 sides equal).
        let eq = compute_shape_rect(WorldShapeKind::Triangle, [10.0, 20.0], [110.0, 50.0], Modifiers::SHIFT).unwrap();
        let side_base = eq[2];
        let side_left = (eq[2] * 0.5).hypot(eq[3]);
        assert!((side_base - 100.0).abs() < 1e-6 && (side_left - side_base).abs() < 1e-6, "equilateral: {eq:?}");

        // Alt expands symmetrically around start.
        let centered = compute_shape_rect(WorldShapeKind::Ellipse, [100.0, 100.0], [140.0, 125.0], Modifiers::ALT).unwrap();
        assert_eq!(centered, [60.0, 75.0, 80.0, 50.0]);

        // Shift + Alt centers an exact equilateral triangle.
        let eq_c = compute_shape_rect(WorldShapeKind::Triangle, [100.0, 100.0], [150.0, 110.0], Modifiers::SHIFT | Modifiers::ALT).unwrap();
        assert!((eq_c[0] + eq_c[2] * 0.5 - 100.0).abs() < 1e-6);
        assert!((eq_c[1] + eq_c[3] * 0.5 - 100.0).abs() < 1e-6);
        assert!((eq_c[2] - (eq_c[2] * 0.5).hypot(eq_c[3])).abs() < 1e-6);

        // Degenerate or non-finite inputs return None cleanly.
        assert!(compute_shape_rect(WorldShapeKind::Rectangle, [10.0, 10.0], [10.4, 10.2], Modifiers::NONE).is_none());
        assert!(compute_shape_rect(WorldShapeKind::Rectangle, [10.0, 10.0], [100.0, 10.2], Modifiers::NONE).is_none());
        assert!(compute_shape_rect(WorldShapeKind::Rectangle, [f64::NAN, 10.0], [50.0, 50.0], Modifiers::NONE).is_none());
    }

    #[test]
    fn rasterize_shape_mask_handles_all_kinds_modes_styles_joins_and_radii() {
        let canvas = GeomRect::from_size(GeomSize::new(220, 220));
        let rect = [40.0, 40.0, 140.0, 120.0];
        for kind in [WorldShapeKind::Rectangle, WorldShapeKind::Triangle, WorldShapeKind::Ellipse] {
            for mode in [WorldShapeMode::Outline, WorldShapeMode::Fill] {
                for style in [WorldLineStyle::Solid, WorldLineStyle::Dashed, WorldLineStyle::Dotted] {
                    for join in [WorldShapeJoin::Miter, WorldShapeJoin::Round, WorldShapeJoin::Bevel] {
                        for radius in [0.0f32, 16.0] {
                            let opts = WorldShapeOptions { mode, stroke_width: 8.0, opacity: 0.7, style, join, corner_radius: radius };
                            let (bounds, mask) = rasterize_shape_mask(kind, rect, 8.0, f64::from(radius), opts, canvas)
                                .unwrap_or_else(|| panic!("expected mask for {kind:?} {mode:?} {style:?} {join:?} r={radius}"));
                            assert!(!bounds.is_empty());
                            assert!(mask.iter().any(|&v| v == 255), "expected full-coverage pixel for {kind:?} {mode:?}");
                        }
                    }
                }
            }
        }
        // Tiny shape with very thick stroke and extreme corner radius never panics.
        for kind in [WorldShapeKind::Rectangle, WorldShapeKind::Triangle, WorldShapeKind::Ellipse] {
            let opts = WorldShapeOptions { mode: WorldShapeMode::Outline, stroke_width: 40.0, corner_radius: 500.0, ..Default::default() };
            assert!(rasterize_shape_mask(kind, [100.0, 100.0, 4.0, 4.0], 40.0, 500.0, opts, canvas).is_some());
        }
        // Non-finite stroke width in Outline mode returns None cleanly.
        assert!(rasterize_shape_mask(WorldShapeKind::Rectangle, rect, f64::NAN, 0.0, WorldShapeOptions::default(), canvas).is_none());
    }

    #[test]
    fn outline_interior_is_hollow_and_fill_interior_is_solid() {
        let canvas = GeomRect::from_size(GeomSize::new(200, 200));
        let rect = [40.0, 40.0, 120.0, 120.0];
        let sample = |bounds: GeomRect, mask: &[u8], x: i32, y: i32| -> u8 {
            if x < bounds.x0 || x >= bounds.x1 || y < bounds.y0 || y >= bounds.y1 {
                return 0;
            }
            mask[((y - bounds.y0) as usize) * (bounds.width() as usize) + ((x - bounds.x0) as usize)]
        };
        for kind in [WorldShapeKind::Rectangle, WorldShapeKind::Triangle, WorldShapeKind::Ellipse] {
            let (ob, om) =
                rasterize_shape_mask(kind, rect, 6.0, 0.0, WorldShapeOptions { mode: WorldShapeMode::Outline, ..Default::default() }, canvas).unwrap();
            let (fb, fm) = rasterize_shape_mask(kind, rect, 6.0, 0.0, WorldShapeOptions { mode: WorldShapeMode::Fill, ..Default::default() }, canvas).unwrap();
            // Center of shape (100, 115 is cleanly inside all 3 shapes including triangle).
            assert_eq!(sample(ob, &om, 100, 115), 0, "{kind:?} outline should be hollow at center");
            assert_eq!(sample(fb, &fm, 100, 115), 255, "{kind:?} fill should be solid at center");
            // Outside top-left corner of bounding box (42, 42) is inside Rectangle, outside Triangle & Ellipse.
            let tl = sample(fb, &fm, 42, 42);
            match kind {
                WorldShapeKind::Rectangle => assert_eq!(tl, 255, "rectangle fill covers top-left corner"),
                WorldShapeKind::Triangle | WorldShapeKind::Ellipse => assert_eq!(tl, 0, "{kind:?} fill must not cover top-left bounding corner"),
            }
        }
    }
}
